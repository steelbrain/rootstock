//! Vector instructions translated as one with those behind them, against the same translated one at a time.
//! Each program is also interrupted after every host instruction.
#![cfg(target_arch = "x86_64")]

use std::sync::atomic::{AtomicU32, Ordering};

use a64_tests::case::Case;
use a64_tests::compare::compare_program;
use a64_tests::places::wrong;
use a64_tests::{
    CODE_AT, Disturbance, Disturbed, Machine, Outcome, State, WINDOW_AT, WINDOW_BYTES, Window,
};
use by_hand::Translator;
use run_user::{Error, Tester};
use runtime::{Hints, Host, Peek, Reach, Translate, Undone};
use state::{Cpu, Features, Plan, Vcpu};
use unit::{Ctx, Home, Unit};
use xlate::{Request, translate};

/// Translates as [`Translator`], or one instruction at a time where the last word is [`MARK`], which no
/// program reaches.
struct Either {
    translator: Translator,
    plan: Plan,
}

const MARK: u32 = 0xdead;

/// How many instructions were taken into the one before them.
static TAKEN_IN: AtomicU32 = AtomicU32::new(0);
/// How many units leave the smallest byte to be worked out.
static SEARCHES: AtomicU32 = AtomicU32::new(0);

impl Translate for Either {
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        ctx: Ctx,
        hints: &Hints<'_>,
        peek: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool {
        if words.contains(&MARK) {
            let request = Request {
                words,
                entry,
                ctx,
                tagged: hints.tagged,
                ends: hints.ends,
                splits: &unit::Words::NONE,
                plan: &self.plan,
                limit: 1,
            };
            translate(&request, peek, out);
        } else {
            self.translator
                .translate(words, entry, ctx, hints, peek, out);
            let more = out.side.iter().map(|row| u32::from(row.len) - 1).sum();
            TAKEN_IN.fetch_add(more, Ordering::Relaxed);
            let left_out = |home: &Home| matches!(home, Home::Smallest(_));
            let search = out.maps.iter().any(|map| map.v.iter().any(left_out));
            SEARCHES.fetch_add(search.into(), Ordering::Relaxed);
        }
        assert_eq!(out.check(), Ok(()));
        assert_eq!(wrong(out, words, &self.plan.map), [], "{words:#010x?}");
        true
    }

    fn operate(&mut self, number: u16, cpu: &mut Cpu, word: u32) {
        self.translator.operate(number, cpu, word);
    }

    fn access(
        &mut self,
        number: u16,
        vcpu: &mut Vcpu,
        word: u32,
        host: &mut dyn Host,
    ) -> Result<(), Undone> {
        self.translator.access(number, vcpu, word, host)
    }

    fn reach(&mut self, vcpu: &Vcpu, word: u32) -> Option<Reach> {
        self.translator.reach(vcpu, word)
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, end: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 32) % u64::from(end)) as u32
    }

    /// Few registers, so that they often are the same: in either plan's homes, and beyond the smaller's.
    fn register(&mut self) -> u32 {
        [0, 1, 2, 3, 17, 30][self.below(6) as usize]
    }

    fn vector(&mut self) -> u128 {
        (0..16).fold(0, |all, _| {
            let byte = [0, 1, 0x7f, 0x80, 0xff, self.below(256), self.below(256)];
            all << 8 | u128::from(byte[self.below(7) as usize])
        })
    }
}

/// Bit 30, which says that an instruction takes the upper half.
const UPPER: u32 = 1 << 30;

/// Twice four rounds of SHA-256 as code has them: a copy of abcd, SHA256H and SHA256H2, mostly with the
/// right registers, and something before, between or behind these.
fn rounds(random: &mut Random) -> Vec<u32> {
    let mut program = Vec::new();
    for _ in 0..2 {
        let mut register = |usual: u32| match random.below(24) {
            0 => random.register(),
            _ => usual,
        };
        let [abcd, efgh, copy, words] = [0, 1, 2, 17].map(&mut register);
        let copied = register(abcd);
        let halves = [
            0x4ea0_1c00 | copied << 16 | copied << 5 | copy,
            0x5e00_4000 | register(words) << 16 | efgh << 5 | abcd,
            0x5e00_5000 | words << 16 | register(copy) << 5 | register(efgh),
        ];
        for half in halves {
            program.push(half);
            if random.below(2) == 0 {
                let mut other = |usual| match random.below(8) {
                    0 => random.register(),
                    _ => usual,
                };
                let [d, n, m] = [30, 3, 30].map(&mut other);
                // SHA256SU1, SHA256SU0, ADD, SHA512SU0
                let op = [
                    0x5e00_6000 | m << 16,
                    0x5e28_2800,
                    0x4ea0_8400 | m << 16,
                    0xcec0_8000,
                ];
                program.push(op[random.below(4) as usize] | n << 5 | d);
            }
        }
    }
    program
}

/// A comparison, and what tells whether any of its lanes has ones or all have, mostly with the right registers and sizes; often of
/// registers that are known to be zero above the lanes.
fn any_lane(random: &mut Random) -> Vec<u32> {
    let mut program = Vec::new();
    let full = random.below(2) * UPPER;
    let [n, m, mask, found] = [0; 4].map(|_| random.register());
    for register in [n, m] {
        if random.below(2) == 0 {
            // MOV of 8 bytes to itself
            program.push(0x0ea0_1c00 | register << 16 | register << 5 | register);
        }
    }
    let size = random.below(if full == 0 { 3 } else { 4 });
    program.push(match random.below(12) as usize {
        // CMEQ, CMGT, CMGE, CMHI, CMHS, CMTST
        op @ 0..7 => {
            let op = [
                0x2e20_8c00,
                0x2e20_8c00,
                0x0e20_3400,
                0x0e20_3c00,
                0x2e20_3400,
                0x2e20_3c00,
                0x0e20_8c00,
            ][op];
            op | full | size << 22 | m << 16 | n << 5 | mask
        }
        // CMEQ, CMLT, CMGT, CMGE and CMLE with 0
        op => {
            let op = [
                0x0e20_9800,
                0x0e20_a800,
                0x0e20_8800,
                0x2e20_8800,
                0x2e20_9800,
            ][op - 7];
            op | full | size << 22 | n << 5 | mask
        }
    });
    // UMAXV or UMINV, which has lanes of S in 16 bytes alone.
    let of = match random.below(6) {
        0 => random.below(3),
        _ => size.min(2),
    };
    let of = if full == 0 { of.min(1) } else { of };
    let from = if random.below(12) == 0 { n } else { mask };
    let across = [0x2e30_a800, 0x2e30_a800, 0x2e31_a800][random.below(3) as usize];
    program.push(across | full | of << 22 | from << 5 | found);
    // FMOV W3, S; TBNZ W3, #0 or TBZ over one instruction, which is CMEQ again
    let branch = [0x3700_0043, 0x3600_0043][random.below(2) as usize];
    program.extend([
        0x1e26_0003 | found << 5,
        branch,
        0x2e20_8c00 | m << 16 | n << 5 | mask,
    ]);
    program
}

/// Operations on 8 bytes, or 16, of registers of which most are known to be zero above their 8 bytes: what has zeros there by itself is
/// not cleared again.
fn low_halves(random: &mut Random) -> Vec<u32> {
    let mut program = Vec::new();
    for register in [0, 1, 2, 3, 17, 30] {
        if random.below(8) != 0 {
            // MOV of 8 bytes to itself
            program.push(0x0ea0_1c00 | register << 16 | register << 5 | register);
        }
    }
    for _ in 0..4 {
        let [d, n, m] = [0; 3].map(|_| random.register());
        let size = random.below(3) << 22;
        // BSL, BIT, BIF, UABD, SABD, UABA, CMGE, CMHS, CMHI, CMGT, AND, ADD
        let op = [
            0x2e60_1c00,
            0x2ea0_1c00,
            0x2ee0_1c00,
            0x2e20_7400 | size,
            0x0e20_7400 | size,
            0x2e20_7c00 | size,
            0x0e20_3c00 | size,
            0x2e20_3c00 | size,
            0x2e20_3400 | size,
            0x0e20_3400 | size,
            0x0e20_1c00,
            0x0e20_8400 | size,
        ][random.below(12) as usize];
        let full = u32::from(random.below(4) == 0) * UPPER;
        program.push(op | full | m << 16 | n << 5 | d);
    }
    program
}

/// Two shifts that mostly make a rotation: SHL and SRI, or USHR and SLI, with what may come behind.
fn rotations(random: &mut Random) -> Vec<u32> {
    let size = 1 + random.below(3);
    let bits = 8 << size;
    let left = match random.below(3) {
        0 => bits / 2,
        _ => random.below(bits),
    };
    let full = if size == 3 {
        UPPER
    } else {
        random.below(2) * UPPER
    };
    let [d, n] = [0; 2].map(|_| random.register());
    let right = |by: u32| (2 * bits - by) << 16;
    let mut register = |usual: u32| match random.below(16) {
        0 => random.register(),
        _ => usual,
    };
    let [other, from] = [d, n].map(&mut register);
    let missing = match random.below(16) {
        0 => 1 + random.below(bits),
        _ => bits - left,
    };
    let words = if random.below(2) == 0 {
        // SHL, SRI
        [
            0x0f00_5400 | (bits + left) << 16,
            0x2f00_4400 | right(missing),
        ]
    } else {
        // USHR, SLI
        let by = missing.min(bits - 1);
        [
            0x2f00_0400 | right(bits - left),
            0x2f00_5400 | (bits + bits - by) << 16,
        ]
    };
    vec![
        words[0] | full | n << 5 | d,
        words[1] | full | from << 5 | other,
        // EOR of both
        0x6e20_1c00 | n << 16 | d << 5 | random.register(),
    ]
}

/// Four times four rounds of SHA-1 as code has them, mostly with the right registers: the sum of words and constant, SHA1H of the
/// state, the rounds, and the words to come, in some order.
fn rounds_of_sha1(random: &mut Random) -> Vec<u32> {
    let mut program = Vec::new();
    for step in 0..4 {
        let mut register = |usual: u32| match random.below(24) {
            0 => random.register(),
            _ => usual,
        };
        // E changes between two registers.
        let (e, next) = if step % 2 == 0 { (1, 2) } else { (2, 1) };
        let [abcd, old, e, next, sum, words] = [0, 0, e, next, 3, 17].map(&mut register);
        let last = register(30);
        let rounds = [0x5e00_0000, 0x5e00_1000, 0x5e00_2000][random.below(3) as usize];
        let mut of_state = [
            0x5e28_0800 | old << 5 | next,
            rounds | sum << 16 | e << 5 | abcd,
        ];
        if random.below(4) == 0 {
            of_state.reverse();
        }
        // ADD, SHA1SU0, SHA1SU1
        let of_words = [
            0x4ea0_8400 | last << 16 | words << 5 | sum,
            0x5e00_3000 | last << 16 | sum << 5 | words,
            0x5e28_1800 | last << 5 | words,
        ];
        for one in of_state {
            program.push(one);
            for _ in 0..random.below(3) {
                program.push(of_words[random.below(3) as usize]);
            }
        }
    }
    program
}

/// Rounds of AES of two or three blocks in turns, mostly with the right registers, and the sum behind the last ones.
fn rounds_of_aes(random: &mut Random) -> Vec<u32> {
    // AESE and AESMC, AESD and AESIMC, EOR
    let [round, mix] =
        [[0x4e28_4800, 0x4e28_6800], [0x4e28_5800, 0x4e28_7800]][random.below(2) as usize];
    let eor = 0x6e20_1c00;
    let mut program = Vec::new();
    let blocks = 2 + random.below(2) as usize;
    let rounds = 1 + random.below(4);
    for at in 0..=rounds {
        for block in &[0, 1, 17][..blocks] {
            let mut register = |usual: u32| match random.below(32) {
                0 => random.register(),
                _ => usual,
            };
            let block = register(*block);
            let key = register([2, 3, 30][at as usize % 3]);
            if at == rounds {
                let [to, from] = [block; 2].map(&mut register);
                let (n, m) = if random.below(2) == 0 {
                    (from, key)
                } else {
                    (key, from)
                };
                program.push(eor | m << 16 | n << 5 | to);
                continue;
            }
            program.push(round | key << 5 | block);
            // The last round has no mixing.
            if at + 1 != rounds || random.below(8) == 0 {
                program.push(mix | block << 5 | block);
            }
        }
        if random.below(12) == 0 {
            let [d, n, m] = [0; 3].map(|_| random.register());
            program.push(eor | m << 16 | n << 5 | d);
        }
    }
    program
}

/// SDOT or UDOT into several registers, as a layer of a neural network has them.
fn dots(random: &mut Random) -> Vec<u32> {
    let first = random.below(2) << 29;
    let (weights, lanes) = (1 + random.below(3), 1 + random.below(4));
    let by_lane = random.below(4) != 0;
    let mut program = Vec::new();
    for sum in 0..2 + random.below(10) {
        let mut register = |usual: u32| match random.below(48) {
            0 => random.register(),
            _ => usual,
        };
        let sums = [16, 17, 18, 19, 8, 9, 28, 31];
        let d = register(sums[sum as usize % sums.len()]);
        let n = register([0, 1, 12, 29][(sum % (weights + 1)) as usize]);
        let m = register([4, 5, 6, 10][(sum / 2 % lanes) as usize]);
        let kind = if random.below(24) == 0 {
            first ^ 1 << 29
        } else {
            first
        };
        // Some have only the lower half.
        let kind = kind | u32::from(random.below(24) != 0) << 30;
        let highest = if random.below(3) == 0 { 4 } else { 1 };
        let lane = random.below(highest);
        program.push(if by_lane {
            0x0f80_e000 | kind | (lane & 1) << 21 | (lane >> 1) << 11 | (m & 15) << 16 | n << 5 | d
        } else {
            0x0e80_9400 | kind | m << 16 | n << 5 | d
        });
    }
    program
}

/// Products of matrices of bytes into several registers, as a layer of a neural network has them.
fn matrices(random: &mut Random) -> Vec<u32> {
    // SMMLA, USMMLA and UMMLA.
    let first = [0x4e80_a400, 0x4e80_ac00, 0x4e80_a400, 0x6e80_a400][random.below(4) as usize];
    let (inputs, weights) = (1 + random.below(4), 1 + random.below(5));
    let is_turned = random.below(2) == 0;
    let mut program = Vec::new();
    for sum in 0..2 + random.below(12) {
        let mut register = |usual: u32| match random.below(48) {
            0 => random.register(),
            _ => usual,
        };
        let sums = [16, 17, 18, 19, 8, 9, 28, 31, 7, 20];
        let d = register(sums[sum as usize % sums.len()]);
        let input = register([0, 1, 12, 29][(sum % inputs) as usize]);
        let weight = register([4, 5, 6, 10, 30][(sum / inputs % weights) as usize]);
        let [n, m] = if is_turned {
            [weight, input]
        } else {
            [input, weight]
        };
        let op = if random.below(24) == 0 {
            0x4e80_a400
        } else {
            first
        };
        program.push(op | m << 16 | n << 5 | d);
    }
    program
}

/// Instructions of SHA-1 and SHA-256 between loads and stores of two registers each. On an x86 CPU those are of
/// 256 bits, and what clears the upper halves for the CPU's own instructions comes between.
fn hashes_between_pairs(random: &mut Random) -> Vec<u32> {
    // LDP or STP of Q registers at X0 and up to 1008 bytes
    let pair = |random: &mut Random| {
        let op = [0xad40_0000, 0xad00_0000][random.below(2) as usize];
        let first = [0, 1, 2, 16, 29][random.below(5) as usize];
        op | random.below(32) << 15 | (first + 1) << 10 | first
    };
    let mut program = vec![pair(random)];
    for _ in 0..4 {
        // SHA256H, SHA256H2, SHA256SU0, SHA256SU1, SHA1C, SHA1P, SHA1M, SHA1SU0, SHA1SU1, SHA1H
        let of_two = [
            0x5e00_4000,
            0x5e00_5000,
            0x5e00_6000,
            0x5e00_0000,
            0x5e00_1000,
            0x5e00_2000,
            0x5e00_3000,
        ];
        let of_one = [0x5e28_2800, 0x5e28_1800, 0x5e28_0800];
        let [d, n, m] = [0; 3].map(|_| random.register());
        program.push(match random.below(10) as usize {
            op @ 0..7 => of_two[op] | m << 16 | n << 5 | d,
            op => of_one[op - 7] | n << 5 | d,
        });
        if random.below(2) == 0 {
            program.push(pair(random));
        }
    }
    program.push(pair(random));
    program
}

/// The two halves of something in either order, mostly with the same sources, and what may come behind.
fn program(random: &mut Random) -> Vec<u32> {
    let unsigned = random.below(2) << 29;
    let size = random.below(3);
    let first = match random.below(3) {
        0 => {
            // ADDL, SUBL, ABAL, ABDL, MLAL, MLSL, MULL
            let op = [0, 2, 5, 7, 8, 10, 12, 12][random.below(8) as usize];
            0x0e20_0000 | size << 22 | random.register() << 16 | op << 12
        }
        1 => {
            // MLAL, MLSL, MULL by a lane of 16 or 32 bits. Bits 20 and 21 are of the lane or the register.
            let op = [2, 6, 10, 10][random.below(4) as usize];
            let size = 1 + random.below(2);
            let lane = random.below(4) << 20 | random.below(2) << 11;
            0x0f00_0000 | size << 22 | lane | random.below(4) << 16 | op << 12
        }
        _ => 0x0f00_a400 | (8 << size | random.below(8 << size)) << 16,
    };
    let first = first | unsigned | random.register() << 5;
    let [one, other] = [random.register(), random.register()];
    let mut second = first;
    if random.below(8) == 0 {
        second = second & !(31 << 5) | random.register() << 5;
    }
    let order = random.below(2) * UPPER;
    let mut words = vec![first | order | one, second | (order ^ UPPER) | other];
    let (low, high) = if order == 0 {
        (one, other)
    } else {
        (other, one)
    };
    match random.below(4) {
        // UZP2, and mostly of these two, with elements of any size but D.
        0..3 => {
            let size = (first >> 22 & 3).min(2);
            words.push(0x4e00_5800 | size << 22 | high << 16 | low << 5 | random.register());
        }
        // UADDW
        _ => words.push(0x2e20_1000 | low << 16 | high << 5 | random.register()),
    }
    words
}

/// Up to eight products of 16 bits for up to four registers, in any order, mostly with sources that none of them writes: what the turns
/// of a transform are made of.
fn sums(random: &mut Random) -> Vec<u32> {
    const RESULTS: [u32; 4] = [0, 3, 17, 30];
    let (results, count) = (1 + random.below(4), 2 + random.below(7));
    let halves = random.below(16);
    let mut product = || {
        let result = random.below(results);
        // MULL, MLAL, MLSL, mostly the last two, as the first begins a sum again.
        let op = [0, 1, 1, 1, 2, 2][random.below(6) as usize];
        let source = |random: &mut Random| match random.below(16) {
            0 => RESULTS[random.below(4) as usize],
            _ => [1, 2, 4, 29][random.below(4) as usize],
        };
        let second = if random.below(3) == 0 {
            [0x0e60_c000, 0x0e60_8000, 0x0e60_a000][op] | source(random) << 16
        } else {
            let lane = random.below(4) << 20 | random.below(2) << 11;
            [0x0f40_a000, 0x0f40_2000, 0x0f40_6000][op] | lane | (4 + random.below(2)) << 16
        };
        let upper = halves >> result & 1 ^ u32::from(random.below(16) == 0);
        second | (upper * UPPER) | source(random) << 5 | RESULTS[result as usize]
    };
    (0..count).map(|_| product()).collect()
}

/// Both halves of a register from numbers twice as wide, each as near as it gets, mostly by the same shift, and FPSR's word on it. The
/// second half may be of what the first has written.
fn narrows(random: &mut Random) -> Vec<u32> {
    // From D it is done one half at a time.
    let size = [0, 0, 1, 1, 2][random.below(5) as usize];
    let how = if random.below(3) == 0 {
        // SQXTN, UQXTN, SQXTUN
        [0x0e21_4800, 0x2e21_4800, 0x2e21_2800][random.below(3) as usize] | size << 22
    } else {
        // SQSHRN, UQSHRN, SQSHRUN, and the same rounded
        let op = [0x0f00_9400, 0x2f00_9400, 0x2f00_8400][random.below(3) as usize];
        let bits = 8 << size;
        op | random.below(2) << 11 | (bits + random.below(bits)) << 16
    };
    let to = random.register();
    let mut second = how | UPPER | random.register() << 5 | to;
    if random.below(8) == 0 {
        second ^= 1 << [0, 11, 16, 29][random.below(4) as usize];
    }
    // MSR FPSR, XZR and MRS X1, FPSR
    let first = how | random.register() << 5 | to;
    vec![0xd51b_443f, first, second, 0xd53b_4421]
}

/// A division, of the numbers too that x86 has no answer for, and mostly the MSUB that makes its remainder.
fn divisions(random: &mut Random) -> Vec<u32> {
    let mut program: Vec<u32> = [0, 1, 2, 3, 17, 30]
        .map(|register| {
            // MOVZ of 0 to 7, MOVN of the same, which begins at -1, the smallest number of 64 bits, that of 32, MOVN of any
            let small = random.below(8) << 5;
            let any = random.below(0x1_0000) << 5 | random.below(4) << 21;
            let all = [
                0xd280_0000 | small,
                0x9280_0000 | small,
                0xd2f0_0000,
                0xd2b0_0000,
                0x9280_0000 | any,
            ];
            all[random.below(5) as usize] | register
        })
        .to_vec();
    for _ in 0..2 {
        let wide = random.below(2) << 31;
        let [quotient, n, m] = [0; 3].map(|_| random.register());
        // UDIV or SDIV
        program.push(0x1ac0_0800 | wide | random.below(2) << 10 | m << 16 | n << 5 | quotient);
        if random.below(8) == 0 {
            program.push(0x9100_0400 | random.register() << 5 | random.register());
        }
        let mut register = |usual: u32| match random.below(16) {
            0 => random.register(),
            _ => usual,
        };
        let [mut a, mut b, from] = [quotient, m, n].map(&mut register);
        if random.below(2) == 0 {
            (a, b) = (b, a);
        }
        let wide = wide ^ u32::from(random.below(16) == 0) << 31;
        // MSUB, and seldom MADD
        let op = 0x1b00_8000 ^ u32::from(random.below(16) == 0) << 15;
        program.push(op | wide | b << 16 | from << 10 | a << 5 | random.register());
    }
    program
}

#[test]
fn a_division_makes_its_remainder_as_a_multiplication_does() {
    together_as_alone(divisions, 6_000, Features::default()).unwrap();
}

/// The smallest of 16 bytes, its move to a general register and a branch over one instruction if it is zero
/// or if it isn't, mostly with the right registers, and something between.
fn searches(random: &mut Random) -> Vec<u32> {
    let mut program = Vec::new();
    let [bytes, smallest, result] = [0; 3].map(|_| random.register());
    if random.below(2) == 0 {
        // UMAX of two registers, so that mostly no byte is zero.
        program.push(0x6e20_6400 | random.register() << 16 | bytes << 5 | bytes);
    }
    let mut register = |usual: u32| match random.below(12) {
        0 => random.register(),
        _ => usual,
    };
    let branch = register(result);
    program.extend([
        0x6e31_a800 | bytes << 5 | smallest,
        0x1e26_0000 | register(smallest) << 5 | result,
    ]);
    if random.below(2) == 0 {
        // ADD or SUB of a constant, of 32 bits or 64.
        let op = 0x1100_0000 | random.below(4) << 30 | random.below(4096) << 10;
        program.push(op | random.register() << 5 | random.register());
    }
    program.push(0x3400_0040 | random.below(2) << 24 | branch);
    // ADD X5, X5, #1
    program.push(0x9100_04a5);
    program
}

#[test]
fn a_search_for_a_zero_byte_does_together_what_it_does_alone() {
    together_as_alone(searches, 6_000, Features::default()).unwrap();
}

/// A loop over 16 bytes at a time that ends at a zero byte or a difference, as strlen, memchr, memcmp and
/// strcmp have it, in most of the registers there are. X1 and X2 are the addresses, 16 too low where the first
/// is written back before the load, and X6 counts.
fn search_loop(random: &mut Random) -> (Vec<u32>, bool) {
    let a = random.register();
    let b = (a + 1 + random.below(30)) % 31;
    let other = random.below(31);
    let smallest = [a, b, other][random.below(3) as usize];
    let mut general = random.below(31);
    if [1, 2, 5, 6].contains(&general) {
        general = 9;
    }
    // LDR Q, [X1, #16]!, or behind the load
    let before = random.below(2) == 0;
    let mut body = vec![if before { 0x3cc1_0c20 } else { 0x3cc1_0420 } | a];
    let mut bytes = a;
    match random.below(5) {
        // SUB of itself with a register that is zero, and EOR
        0 => body.push(0x6e20_8400 | 31 << 16 | a << 5 | a),
        1 => body.push(0x6e20_1c00 | 31 << 16 | a << 5 | a),
        2 => {}
        kind => {
            // LDR Q, [X2], #16; CMEQ, and an AND of that with the first
            body.push(0x3cc1_0440 | b);
            body.push(0x6e20_8c00 | b << 16 | a << 5 | b);
            if kind == 3 {
                body.push(0x4e20_1c00 | b << 16 | a << 5 | a);
            } else {
                bytes = b;
            }
        }
    }
    body.extend([
        0x6e31_a800 | bytes << 5 | smallest,
        0x1e26_0000 | smallest << 5 | general,
    ]);
    // ADD X5, X5, #16
    body.extend((0..random.below(3)).map(|_| 0x9100_40a5));
    let back = |length: usize| -(length as i32) as u32 & 0x7_ffff;
    if random.below(2) == 0 {
        body.push(0x3500_0000 | back(body.len()) << 5 | general);
    } else {
        // CBZ over the next three, SUBS X6, X6, #16, and B.HI or B.NE
        body.extend([0x3400_0080 | general, 0xf100_40c6]);
        body.push(0x5400_0000 | back(body.len()) << 5 | [8, 1][random.below(2) as usize]);
    }
    // ADD X5, X5, #1, twice
    body.extend([0x9100_04a5; 2]);
    (body, before)
}

/// Whoever stops a program sees registers that it had between two instructions, and a load that is done by
/// hand or faulted goes on in it.
#[test]
fn a_search_shows_the_smallest_byte_wherever_it_stops() {
    const FIRST: usize = 4096 - 64;
    const SECOND: usize = 8192 - 60;
    let plan = Plan::new(Features::default());
    let translator = || Either {
        translator: Translator::new(plan.clone()),
        plan: plan.clone(),
    };
    SEARCHES.store(0, Ordering::Relaxed);
    for by_hand in [false, true] {
        let mut tester = if by_hand {
            Tester::by_hand(translator(), plan.clone())
        } else {
            Tester::new(translator(), plan.clone())
        }
        .unwrap();
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        for number in 0..300 {
            let (mut words, before) = search_loop(&mut random);
            let mut memory = Box::new([0; WINDOW_BYTES]);
            // Twice the same bytes, but for one, over the ends of two pages.
            let length = random.below(80) as usize;
            for at in 0..length {
                memory[FIRST + at] = 1 + random.below(255) as u8;
                memory[SECOND + at] = memory[FIRST + at];
            }
            memory[SECOND + random.below(84) as usize] ^= 1;
            let mut state = State {
                x: [7; 31],
                sp: 0,
                pc: CODE_AT,
                nzcv: 0,
                v: std::array::from_fn(|_| random.vector()),
                fpcr: 0,
                fpsr: 0,
            };
            state.x[1] = WINDOW_AT + FIRST as u64 - if before { 16 } else { 0 };
            state.x[2] = WINDOW_AT + SECOND as u64;
            state.x[6] = 16 * (1 + u64::from(random.below(8)));
            state.v[31] = 0;
            // Around a word that is undefined.
            words.extend([0x1400_0002, 0]);
            let case = Case {
                words,
                state,
                memory,
            };
            if let Some(wrong) = compare_program(&mut tester, &case) {
                panic!("{number}, by hand {by_hand}: {wrong}");
            }
        }
    }
    let searches = SEARCHES.load(Ordering::Relaxed);
    assert!(searches > 150, "{searches}");
}

/// The first load of a round overwrites the bytes that the last search was about. If it is done by hand, the
/// vCPU goes on at the second one, where only a copy of the bytes tells what the search found.
#[test]
fn a_search_is_told_from_a_copy_of_its_bytes_between_two_loads() {
    // ldr q0, [x1], #16; ldr q1, [x2], #16; uminv b2, v0.16b; fmov w9, s2; cbnz w9 to the first
    let words = [
        0x3cc1_0420,
        0x3cc1_0441,
        0x6e31_a802,
        0x1e26_0049,
        0x35ff_ff89,
    ];
    let mut memory = Box::new([0; WINDOW_BYTES]);
    for (bytes, smallest) in memory.chunks_mut(16).zip([5, 6, 7, 8]) {
        bytes.fill(smallest);
    }
    let mut state = State {
        x: [WINDOW_AT; 31],
        sp: 0,
        pc: CODE_AT,
        nzcv: 0,
        v: [0; 32],
        fpcr: 0,
        fpsr: 0,
    };
    state.x[2] = WINDOW_AT + 4096;
    let case = Case {
        words: words.to_vec(),
        state,
        memory,
    };
    let plan = Plan::new(Features::default());
    let mut tester = Tester::by_hand(Translator::new(plan.clone()), plan).unwrap();
    assert_eq!(compare_program(&mut tester, &case), None);
    let mut told = Vec::new();
    for after in 0..100 {
        let (mut state, mut memory) = (case.state, case.memory.clone());
        let mut window = Window {
            at: WINDOW_AT,
            bytes: &mut memory,
        };
        let mut seen = |state: &mut State, _: &[u8; WINDOW_BYTES]| {
            // Behind the first load of the third round and of those after it.
            if state.pc == CODE_AT + 4 && state.x[1] > WINDOW_AT + 32 {
                told.push((state.x[1] - WINDOW_AT, state.x[9], state.v[2]));
            }
        };
        let by = Disturbance::Interrupt(after);
        tester.run_disturbed(&case.words, &mut state, &mut window, by, &mut seen);
    }
    told.dedup();
    assert_eq!(told, [(48, 6, 6), (64, 7, 7), (80, 8, 8)]);
}

#[test]
fn halves_do_together_what_they_do_alone() {
    together_as_alone(program, 6_000, Features::default()).unwrap();
}

#[test]
fn sums_of_products_do_together_what_they_do_alone() {
    together_as_alone(sums, 6_000, Features::default()).unwrap();
}

#[test]
fn halves_made_narrower_do_together_what_they_do_alone() {
    together_as_alone(narrows, 6_000, Features::default()).unwrap();
}

#[test]
fn rounds_of_sha256_do_together_what_they_do_alone() {
    together_as_alone(rounds, 750, Features::default()).unwrap();
    if is_x86_feature_detected!("sha") {
        together_as_alone(rounds, 750, Features::SHA).unwrap();
    }
}

#[test]
fn a_comparison_and_whether_any_lane_has_it_do_together_what_they_do_alone() {
    together_as_alone(any_lane, 6_000, Features::default()).unwrap();
}

#[test]
fn what_is_zero_above_its_sources_is_what_each_leaves_alone() {
    compare_many(low_halves, 6_000, Features::default()).unwrap();
}

#[test]
fn two_shifts_that_rotate_do_together_what_they_do_alone() {
    together_as_alone(rotations, 6_000, Features::default()).unwrap();
}

#[test]
fn rounds_of_sha1_do_together_what_they_do_alone() {
    // They stay instructions of their own, but leave each other something in a scratch register.
    compare_many(rounds_of_sha1, 750, Features::default()).unwrap();
    if is_x86_feature_detected!("sha") {
        compare_many(rounds_of_sha1, 1_500, Features::SHA).unwrap();
    }
}

#[test]
fn rounds_of_aes_do_together_what_they_do_alone() {
    together_as_alone(rounds_of_aes, 3_000, Features::default()).unwrap();
}

#[test]
fn sums_of_four_products_do_together_what_they_do_alone() {
    let has = is_x86_feature_detected!("avxvnni");
    let least = if has {
        Features::VNNI
    } else {
        Features::default()
    };
    let taken_in = compare_many(dots, 3_000, least).unwrap();
    // Without that each is done alone.
    assert!(!has || taken_in > 3_000, "{taken_in}");
}

#[test]
fn products_of_matrices_do_together_what_they_do_alone() {
    let has = is_x86_feature_detected!("avxvnni");
    let least = if has {
        Features::VNNI
    } else {
        Features::default()
    };
    let taken_in = compare_many(matrices, 3_000, least).unwrap();
    // Without that each is done alone.
    assert!(!has || taken_in > 3_000, "{taken_in}");
}

#[test]
fn hashes_between_pairs_do_what_they_do_alone_wherever_they_are_disturbed() {
    hashes_between_pairs_as_alone(Features::default()).unwrap();
    if is_x86_feature_detected!("sha") {
        hashes_between_pairs_as_alone(Features::SHA).unwrap();
    }
}

fn hashes_between_pairs_as_alone(features: Features) -> Result<(), Error> {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let plan = Plan::new(features);
    let translator = Either {
        translator: Translator::new(plan.clone()),
        plan: plan.clone(),
    };
    let mut tester = Tester::by_hand(translator, plan)?;
    for _ in 0..75 {
        let mut state = State {
            x: [0; 31],
            sp: 0,
            pc: CODE_AT,
            nzcv: 0,
            v: std::array::from_fn(|_| random.vector()),
            fpcr: 0,
            fpsr: 0,
        };
        state.x[0] = WINDOW_AT;
        let mut memory = Box::new([0; WINDOW_BYTES]);
        memory.fill_with(|| random.below(256) as u8);
        let case = Case {
            words: hashes_between_pairs(&mut random),
            state,
            memory,
        };
        assert_eq!(compare_program(&mut tester, &case), None);
    }
    Ok(())
}

/// Compares many such programs, most of which have instructions that are done together.
fn together_as_alone(
    program: fn(&mut Random) -> Vec<u32>,
    programs: u32,
    least: Features,
) -> Result<(), Error> {
    let taken_in = compare_many(program, programs, least)?;
    assert!(taken_in > programs / 2, "{taken_in}");
    Ok(())
}

/// Compares such programs, for a host with these features and one with AVX-512 too, and says how many instructions at least became a
/// part of the one before.
fn compare_many(
    program: fn(&mut Random) -> Vec<u32>,
    programs: u32,
    least: Features,
) -> Result<u32, Error> {
    let mut taken_in = u32::MAX;
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let wide = is_x86_feature_detected!("avx512vbmi2") && is_x86_feature_detected!("avx512vl");
    // A process has room for one tester at a time.
    for features in [Some(least), wide.then_some(least.with(Features::AVX512))]
        .into_iter()
        .flatten()
    {
        let plan = Plan::new(features);
        let translator = Either {
            translator: Translator::new(plan.clone()),
            plan: plan.clone(),
        };
        let mut tester = Tester::new(translator, plan)?;
        let mut run = |words: &[u32], state: &mut State, interrupted: u32| {
            let mut memory = Window {
                at: WINDOW_AT,
                bytes: &mut [0; WINDOW_BYTES],
            };
            if interrupted != 0 {
                tester.interrupt_after(interrupted);
            }
            assert_eq!(tester.run(words, state, &mut memory), Outcome::Done);
            tester.was_interrupted()
        };
        TAKEN_IN.store(0, Ordering::Relaxed);
        for count in 0..programs {
            let words = program(&mut random);
            let from = State {
                x: [0; 31],
                sp: 0,
                pc: CODE_AT,
                nzcv: 0,
                v: std::array::from_fn(|_| random.vector()),
                fpcr: 0,
                fpsr: 0,
            };
            // Both jump over the last word.
            let ending = |last: u32| -> Vec<u32> {
                words.iter().copied().chain([0x1400_0002, last]).collect()
            };
            let (one_by_one, words) = (ending(MARK), ending(0xd503_201f));
            let mut alone = from;
            run(&one_by_one, &mut alone, 0);
            let text = || -> Vec<String> {
                let decoded = words.iter().map(|&word| a64::decode(word));
                decoded.map(|inst| inst.to_string()).collect()
            };
            let mut together = from;
            run(&words, &mut together, 0);
            assert_eq!(together, alone, "{:?}", text());
            if count % 16 != 0 {
                continue;
            }
            for instructions in 1.. {
                let mut together = from;
                let interrupted = run(&words, &mut together, instructions);
                assert_eq!(together, alone, "after {instructions} of {:?}", text());
                if !interrupted {
                    break;
                }
            }
        }
        taken_in = taken_in.min(TAKEN_IN.load(Ordering::Relaxed));
    }
    Ok(taken_in)
}

#[test]
fn a_lane_loaded_into_a_register_makes_it_a_long_one() {
    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    let mut state = State {
        x: [7; 31],
        sp: 0,
        pc: CODE_AT,
        nzcv: 0,
        v: [0; 32],
        fpcr: 0,
        fpsr: 0,
    };
    state.x[1] = WINDOW_AT;
    let mut memory = Window {
        at: WINDOW_AT,
        bytes: &mut [1; WINDOW_BYTES],
    };
    // FMOV D30, X0; LD1 {V30.D}[1], [X1]; MOV V1.8B, V30.8B
    let words = [0x9e67_001e, 0x4d40_843e, 0x0ebe_1fc1];
    assert_eq!(tester.run(&words, &mut state, &mut memory), Outcome::Done);
    assert_eq!(state.v[30] as u64, 7);
    assert_ne!(state.v[30], 7);
    assert_eq!(state.v[1], 7);
}

/// LDP of two general registers over the end of a page, of which the second is missing for a moment or for good, or the first: in both
/// orders, with the base among the two, written back, and where the next instruction goes on with one of them. A first half may be in its
/// register when the second one faults, and then the instruction starts again, or a device does it.
#[test]
fn a_load_of_two_registers_over_a_pages_end_starts_again_with_what_its_address_is_made_of() {
    const BASE: u32 = 1;
    const PAGE: u64 = 4096;
    // Post-indexed, with an offset, pre-indexed.
    let [post, offset, pre] = [0xa8c0_0000, 0xa940_0000, 0xa9c0_0000];
    let ldp = |form: u32, [first, second]: [u32; 2], by: u32| {
        form | (by / 8) << 15 | second << 10 | BASE << 5 | first
    };
    let mut programs = Vec::new();
    for pair in [[2, 3], [3, 2], [BASE, 2], [2, BASE], [31, 2], [2, 31]] {
        programs.push((0, ldp(offset, pair, 0), pair));
        programs.push((16, ldp(offset, pair, 16), pair));
        if !pair.contains(&BASE) {
            programs.push((0, ldp(post, pair, 16), pair));
            programs.push((16, ldp(pre, pair, 16), pair));
        }
    }
    // Every value is an address.
    let mut memory = Box::new([0; WINDOW_BYTES]);
    for (n, bytes) in memory.chunks_mut(8).enumerate() {
        bytes.copy_from_slice(&(WINDOW_AT + 8 * n as u64).to_le_bytes());
    }
    let end = WINDOW_AT + WINDOW_BYTES as u64;
    let places =
        [WINDOW_AT + PAGE, end, WINDOW_AT].map(|end| [4, 8, 12, 16].map(|before| end - before));
    let plan = Plan::new(Features::default());
    // One after the other: each has the window at the same place.
    for new in [Tester::new, Tester::by_hand] {
        let mut tester = new(Translator::new(plan.clone()), plan.clone()).unwrap();
        for (at, (before, word, pair)) in places
            .iter()
            .flatten()
            .flat_map(|&at| programs.iter().map(move |&program| (at, program)))
        {
            for next in [None, Some(pair[0]), Some(pair[1])] {
                let mut state = State {
                    x: std::array::from_fn(|n| 0x1111 * n as u64),
                    sp: WINDOW_AT + 2 * PAGE,
                    pc: CODE_AT,
                    nzcv: 0,
                    v: [0; 32],
                    fpcr: 0,
                    fpsr: 0,
                };
                state.x[BASE as usize] = at - before;
                let case = Case {
                    // ldr x4, [x of the pair]
                    words: std::iter::once(word)
                        .chain(next.map(|from| 0xf940_0004 | from << 5))
                        .collect(),
                    state,
                    memory: memory.clone(),
                };
                assert_eq!(compare_program(&mut tester, &case), None, "at {at:x}");
            }
        }
    }
}
