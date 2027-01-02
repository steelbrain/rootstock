//! Random loops of floating-point instructions against `soft`: what a unit does once it has [learnt](super::super::learns) that an
//! instruction meets what it can't do by itself, and what it does before that.
//!
//! Each turn takes other numbers from memory, and most of them are such that something is told of them: negative ones, infinities, NaNs,
//! denormal ones, and those at the end of what an integer holds. FPCR changes on the way, FPSR is read and cleared, NZCV goes on from one
//! turn to the next, and some words are passed by, so that code begins in the middle. At an interrupt the registers have to be what they
//! were in front of some word of the program.
//!
//! One of eight learns as real programs do, by meeting such numbers a hundred times. The others are told at once, as that takes a
//! hundredth of the time.
//!
//! `LEARNT=20000 LEARNT_FIRST=3000` takes the 3001st to the 23000th program.
use core::cell::Cell;
use std::sync::{Mutex, PoisonError};

use a64_tests::{Disturbance, Disturbed};

use super::*;

/// Of X: where the numbers are, two values for FPCR, what FPSR is read with, the sum of what was read, for one such value, how many turns
/// are left, where this one has its numbers, a sum of results, and how far that place is from the first.
const BASE: u32 = 19;
const MODES: u32 = 20;
const OTHER_MODES: u32 = 21;
const TOLD_BY: u32 = 22;
const TOLD: u32 = 23;
const TELLS: u32 = 24;
const LEFT: u32 = 25;
const HERE: u32 = 26;
const SUM: u32 = 27;
const FAR: u32 = 28;
/// Of V: a sum of results.
const SUMS: u32 = 31;
/// Numbers of each size, and integers. A turn begins up to 0x3f0 bytes into each.
const AREA: usize = 0x500;
const AREAS: [Size; 4] = [Size::H, Size::S, Size::D, Size::B];
const NOP: u32 = 0xd503_201f;
/// Each test here has a tester's place in memory for itself, where one process runs them all, as `cargo test` does.
static ALONE: Mutex<()> = Mutex::new(());

struct Loop {
    words: Vec<u32>,
    before: State,
    memory: Box<[u8; WINDOW_BYTES]>,
}

/// The state in front of a word, and what FPSR may have otherwise by then.
struct Moment {
    state: State,
    loose: u32,
}

/// By what the exceptions of an instruction are told of anew each time.
const CLEAR_FPSR: u32 = 0xd51b_443f;
const READ_FPSR: u32 = 0xd53b_4420 | TELLS;

fn set_fpcr(from: u32) -> u32 {
    0xd51b_4400 | from
}

/// LDR Q of some of the turn's numbers.
fn load(random: &mut Random, area: usize, register: u32) -> u32 {
    0x3dc0_0000 | place(random, area) << 10 | HERE << 5 | register
}

/// Where some of them are, in 16 bytes.
fn place(random: &mut Random, area: usize) -> u32 {
    (area * AREA / 16) as u32 + random.below(16) as u32
}

/// The registers that a program computes with.
struct Registers {
    vectors: [u32; 4],
    generals: [u32; 3],
}

impl Registers {
    fn vector(&self, random: &mut Random) -> u32 {
        self.vectors[random.below(4) as usize]
    }

    fn general(&self, random: &mut Random) -> u32 {
        self.generals[random.below(3) as usize]
    }

    /// A form with some of them, and before it what gives the first operand another number each turn.
    fn floats(&self, random: &mut Random, form: u32, words: &mut Vec<u32>) {
        let inst = decode(form);
        let fields = fields(&inst).or(vector_fields(&inst)).unwrap_or_default();
        let word = fields.iter().fold(form, |word, field| {
            let register = match field {
                Field::General(_) => self.general(random),
                _ => self.vector(random),
            };
            word | field.with(register)
        });
        let area = match inst {
            Inst::VNarrow { esz: Size::H, .. } | Inst::Bfcvt { .. } => 1,
            Inst::VNarrow { .. } => 2,
            Inst::IntToFp { .. } | Inst::VFixed { to_int: false, .. } => 3,
            Inst::V2 {
                op: V2Op::Scvtf | V2Op::Ucvtf | V2Op::Cnt,
                ..
            } => 3,
            Inst::Fp1 { size, .. }
            | Inst::Fp2 { size, .. }
            | Inst::Fp3 { size, .. }
            | Inst::Fcmp { size, .. }
            | Inst::Fccmp { size, .. }
            | Inst::FcmpZero { size, .. }
            | Inst::FpToInt { size, .. }
            | Inst::Fcvt { from: size, .. } => area_of(size),
            _ if vector_fields(&inst).is_some() => area_of(lanes_of(&inst).0),
            _ => random.below(3) as usize,
        };
        for field in fields {
            let is_operand = match field {
                Field::Vector(at) | Field::General(at) | Field::LowVector(at) => at != 0,
            };
            if !is_operand || random.below(3) == 0 {
                continue;
            }
            match field {
                Field::General(at) => {
                    let register = word >> at & 31;
                    if register == 31 {
                        continue;
                    }
                    words.push(load_general(random, register));
                    if random.below(3) == 0 {
                        words.push(shifted(random, register));
                    }
                }
                Field::Vector(at) => words.push(load(random, area, word >> at & 31)),
                Field::LowVector(at) => words.push(load(random, area, word >> at & 15)),
            }
        }
        // What it says itself, and no other one said before.
        if random.below(4) == 0 {
            words.push(CLEAR_FPSR);
            words.push(word);
            tell(words);
        } else {
            words.push(word);
        }
    }
}

/// Adds what FPSR says to the sum of that.
fn tell(words: &mut Vec<u32>) {
    words.push(READ_FPSR);
    words.push(0x8a00_0000 | TOLD_BY << 16 | TELLS << 5 | TELLS);
    words.push(0x8b00_0000 | TELLS << 16 | TOLD << 5 | TOLD);
}

/// LDR X or LDR W of an integer.
fn load_general(random: &mut Random, register: u32) -> u32 {
    let place = place(random, 3);
    let load = if random.below(2) == 0 {
        0xf940_0000 | (2 * place) << 10
    } else {
        0xb940_0000 | (4 * place) << 10
    };
    load | HERE << 5 | register
}

/// LSR by some bits, of X or W: the number is positive then, and the code of a conversion may know it.
fn shifted(random: &mut Random, register: u32) -> u32 {
    let by = 1 + random.below(31) as u32;
    let form = [0xd340_fc00, 0x5300_7c00][random.below(2) as usize];
    form | by << 16 | register << 5 | register
}

fn area_of(size: Size) -> usize {
    AREAS.iter().position(|&its| its == size).unwrap_or(2)
}

/// Those whose code has more than one way to go, or changes once they have asked for help often.
fn is_likely(name: &str) -> bool {
    let kinds = [
        "fsqrt", "fdiv", "frecp", "frsqrt", "frint", "fcvt", "fjcvt", "bfcvt", "ucvtf", "scvtf",
        "faddp", "fmax", "fmin", "fcm", "fccmp", "facg", "fmadd", "fmsub", "fnmadd", "fnmsub",
        "fmla", "fmls",
    ];
    kinds.iter().any(|kind| name.starts_with(kind))
}

/// The bits set in a register, as a compiler counts them.
fn counts(random: &mut Random, registers: &Registers, words: &mut Vec<u32>) {
    let [from, to] = [(); 2].map(|()| registers.general(random));
    // Now and then another register is in the way, and then it is no count.
    let v = registers.vector(random);
    let last = if random.below(8) == 0 {
        registers.vector(random)
    } else {
        v
    };
    if from != 31 {
        words.push(load_general(random, from));
    }
    words.push([0x9e67_0000, 0x1e27_0000][random.below(2) as usize] | from << 5 | v);
    words.push(0x0e20_5800 | v << 5 | v);
    words.push([0x0e31_b800, 0x2e30_3800][random.below(2) as usize] | v << 5 | last);
    words.push([0x9e66_0000, 0x1e26_0000][random.below(2) as usize] | v << 5 | to);
}

/// A quotient of integers, which are both 0 in each turn or in some, or a product of 0 and an infinity, and what is made of that: the code
/// may take it for a number.
fn invalid(random: &mut Random, registers: &Registers, words: &mut Vec<u32>) {
    let is_product = random.below(2) == 0;
    // Singles get to an infinity in fewer steps.
    let double = if is_product {
        0
    } else {
        (random.below(2) as u32) << 22
    };
    let [n, m] = [(); 2].map(|()| registers.vector(random));
    // One of the integers goes on beside the quotient.
    let mut d = registers.vector(random);
    while [n, m].contains(&d) {
        d = (d + 1) % 31;
    }
    for v in [n, m] {
        // XZR half of the time.
        let from = if random.below(2) == 0 {
            31
        } else {
            registers.general(random)
        };
        if from != 31 {
            words.push(load_general(random, from));
            words.push(shifted(random, from));
        }
        // SCVTF from X.
        words.push(0x9e22_0000 | double | from << 5 | v);
        if is_product {
            // To the eighth power, which is infinite from 65536 on.
            words.extend([0x1e20_0800 | v << 16 | v << 5 | v; 3]);
        }
    }
    // An FMADD of both, behind which they are known to be numbers.
    words.push(0x1f00_0000 | double | n << 16 | m << 10 | n << 5 | d);
    // FMUL or FDIV.
    let form = if is_product { 0x1e20_0800 } else { 0x1e20_1800 };
    words.push(form | double | m << 16 | n << 5 | d);
    // Of two NaNs ARM takes the addend's in FMADD, FMSUB, FNMADD and FNMSUB, for which the code does nothing more if that is a number.
    let [factor, to] = [(); 2].map(|()| registers.vector(random));
    let area = if double == 0 { 1 } else { 2 };
    if factor != d {
        words.push(load(random, area, factor));
    }
    let form = [0, 0, 0x8000, 0x20_0000, 0x20_8000][random.below(5) as usize];
    words.push(0x1f00_0000 | form | double | n << 16 | d << 10 | factor << 5 | to);
}

/// FMLA or FMLS of two or four lanes, half a register: what is above them gets zero, whatever a mode of rounding makes of zero less zero.
fn halves(random: &mut Random, registers: &Registers, words: &mut Vec<u32>) {
    let (form, area) = [(0x0e40_0c00, 0), (0x0e20_cc00, 1)][random.below(2) as usize];
    let [n, m, d] = [(); 3].map(|()| registers.vector(random));
    words.push(set_fpcr([MODES, OTHER_MODES][random.below(2) as usize]));
    let new = [n, m, d][random.below(3) as usize];
    words.push(load(random, area, new));
    let less = (random.below(2) as u32) << 23;
    words.push(form | less | m << 16 | n << 5 | d);
}

/// The words of a loop.
fn body(random: &mut Random, likely: &[&Vec<u32>], all: &[&Vec<u32>]) -> Vec<u32> {
    let mut others = (0..19).collect::<Vec<u32>>();
    let mut general = || others.remove(random.below(others.len() as u64) as usize);
    let generals = [general(), general(), 31];
    let registers = Registers {
        vectors: [(); 4].map(|()| random.below(31) as u32),
        generals,
    };
    // To the turn's numbers.
    let mut words = vec![0x8b00_0000 | FAR << 16 | BASE << 5 | HERE];
    for _ in 0..1 + random.below(6) {
        let forms = if random.below(4) == 0 { all } else { likely };
        let form = forms[random.below(forms.len() as u64) as usize];
        let form = form[random.below(form.len() as u64) as usize];
        let start = words.len();
        match random.below(13) {
            0 => counts(random, &registers, &mut words),
            1 => invalid(random, &registers, &mut words),
            2 => halves(random, &registers, &mut words),
            _ => registers.floats(random, form, &mut words),
        }
        match random.below(16) {
            0..=5 => {
                let register = registers.vector(random);
                words.push(0x4ee0_8400 | register << 16 | SUMS << 5 | SUMS);
            }
            6 | 7 => tell(&mut words),
            8 | 9 => words.push(CLEAR_FPSR),
            10 => words.push(set_fpcr([MODES, OTHER_MODES][random.below(2) as usize])),
            11 | 12 => {
                let form = [0xba00_0000, 0xfa00_0000][random.below(2) as usize];
                words.push(form | registers.general(random) << 16 | SUM << 5 | SUM);
            }
            13 | 14 => {
                // TBZ of the turns that are left: past what this step was.
                let bit = random.below(3) as u32;
                let by = (words.len() - start + 1) as u32;
                words.insert(start, 0x3600_0000 | bit << 19 | by << 5 | LEFT);
            }
            _ => {}
        }
    }
    let register = registers.vector(random);
    words.extend([
        0x4ee0_8400 | register << 16 | SUMS << 5 | SUMS,
        // On by 48 bytes, and around.
        0x9100_0000 | 48 << 10 | FAR << 5 | FAR,
        0x9240_0000 | 60 << 16 | 5 << 10 | FAR << 5 | FAR,
        0xd100_0400 | LEFT << 5 | LEFT,
    ]);
    let back = (words.len() as u32).wrapping_neg() & 0x7_ffff;
    words.push(0xb500_0000 | back << 5 | LEFT);
    words
}

/// A number of a kind that an instruction may not do by itself, or a common one.
fn number(random: &mut Random, size: Size, special: u64) -> u64 {
    if size == Size::B && random.below(4) == 0 {
        // Its last bit says that it is more than half way to the next number of size D or S.
        let below = [11, 40][random.below(2) as usize];
        return 1 << 63 | random.bits() >> below << below | 1 << (below - 1) | random.below(2);
    }
    if size == Size::B {
        return integer(random, 32) << 32 | integer(random, 32);
    }
    if random.below(8) >= special {
        return plain(random, size);
    }
    match random.below(5) {
        4 => without_end(random, size),
        3 => between_integers(random, size),
        0 => {
            let fbits = [0, 0, 1, 16, 31][random.below(5) as usize];
            let borders = borders(size, fbits);
            borders[random.below(borders.len() as u64) as usize]
        }
        1 => a64_tests::values::tiny(random, size),
        _ => float(random, size),
    }
}

/// A quiet NaN, or an infinity or zero, whose product is one.
fn without_end(random: &mut Random, size: Size) -> u64 {
    let (sign, fraction) = match size {
        Size::H => (15, 10),
        Size::S => (31, 23),
        _ => (63, 52),
    };
    let infinity = (1 << sign) - (1 << fraction);
    let payload = random.bits() & 0xff;
    let quiet = infinity | 1 << (fraction - 1) | payload;
    random.below(2) << sign | [quiet, infinity, 0][random.below(3) as usize]
}

/// A number that is rounded to one of two integers, some of them the last that others hold.
fn between_integers(random: &mut Random, size: Size) -> u64 {
    let sign = random.below(2) << (size.bits() - 1);
    if size == Size::H {
        // 0.5, 1.5 and 2.5.
        return sign | [0x3800, 0x3e00, 0x4100][random.below(3) as usize];
    }
    let wholes: [u32; 6] = [0, 1, 2, 126, i32::MAX as u32, u32::MAX];
    let whole = wholes[random.below(6) as usize];
    let value = f64::from(whole) + [0.5, 0.5, 0.25, 0.75][random.below(4) as usize];
    let bits = if size == Size::S {
        (value as f32).to_bits().into()
    } else {
        value.to_bits()
    };
    sign | bits
}

fn memory(random: &mut Random) -> Box<[u8; WINDOW_BYTES]> {
    let mut memory = Box::new([0; WINDOW_BYTES]);
    let special = random.below(9);
    for (area, size) in memory.chunks_mut(AREA).zip(AREAS) {
        let bits = if size == Size::B { 64 } else { size.bits() };
        for place in area.chunks_mut(bits as usize / 8) {
            let number = number(random, size, special).to_le_bytes();
            place.copy_from_slice(&number[..place.len()]);
        }
    }
    memory
}

impl Loop {
    fn new(random: &mut Random, likely: &[&Vec<u32>], all: &[&Vec<u32>]) -> Loop {
        let words = body(random, likely, all);
        let (memory, before) = Loop::numbers(random, &words);
        Loop {
            words,
            before,
            memory,
        }
    }

    /// Others for the same words.
    fn numbers(random: &mut Random, words: &[u32]) -> (Box<[u8; WINDOW_BYTES]>, State) {
        let any = |random: &mut Random| u128::from(random.bits()) << 64 | u128::from(random.bits());
        let modes = [(); 3].map(|()| {
            // Half of the time as programs mostly have it.
            if random.below(2) == 0 {
                0
            } else {
                fpcr(random)
            }
        });
        let mut before = State {
            x: core::array::from_fn(|_| random.bits()),
            sp: random.bits(),
            pc: CODE_AT,
            nzcv: (random.below(16) as u32) << 28,
            v: core::array::from_fn(|_| any(random)),
            fpcr: modes[0],
            fpsr: [1 << 27, INPUT_DENORMAL, INEXACT, UNDERFLOW]
                .into_iter()
                .filter(|_| random.below(3) == 0)
                .fold(0, |all, bits| all | bits),
        };
        // What x86 does not tell as ARM does: docs/differences.md, section 6.
        let changes = |from: u32| words.contains(&set_fpcr(from));
        let flushes = modes[0] & FZ != 0
            || changes(MODES) && modes[1] & FZ != 0
            || changes(OTHER_MODES) && modes[2] & FZ != 0;
        let exact = if flushes { 0 } else { INEXACT | INPUT_DENORMAL };
        let mut set = |register: u32, to: u64| before.x[register as usize] = to;
        set(BASE, WINDOW_AT);
        set(MODES, modes[1].into());
        set(OTHER_MODES, modes[2].into());
        set(TOLD_BY, u64::from(1 << 27 | 7 | exact));
        set(FAR, 0x10 * random.below(0x40));
        (memory(random), before)
    }

    /// What `soft` makes of it: the state in front of each word that it comes to, and behind the last.
    fn trace(&self) -> Vec<Moment> {
        let mut cpu = Cpu::RESET;
        cpu.x = self.before.x;
        cpu.v = self.before.v.map(|v| [v as u64, (v >> 64) as u64]);
        cpu.flags = Flags::from_arm(self.before.nzcv);
        cpu.fpcr = self.before.fpcr;
        cpu.set_fpsr(self.before.fpsr);
        let (mut at, mut loose, mut trace) = (0, 0, Vec::new());
        loop {
            let state = State {
                x: cpu.x,
                pc: CODE_AT + 4 * at as u64,
                nzcv: to_arm(FlagsAt::Saved, cpu.flags, 0),
                v: cpu.v.map(|[a, b]| u128::from(b) << 64 | u128::from(a)),
                fpcr: cpu.fpcr,
                fpsr: cpu.fpsr(),
                ..self.before
            };
            trace.push(Moment { state, loose });
            let Some(&word) = self.words.get(at) else {
                return trace;
            };
            let by = self.other(&mut cpu, word).unwrap_or_else(|| {
                loose |= step(&mut cpu, word);
                1
            });
            at = at.wrapping_add_signed(by);
        }
    }

    /// Does a word that is none of floating point. Gives how many words further it goes on.
    fn other(&self, cpu: &mut Cpu, word: u32) -> Option<isize> {
        let [d, n, m] = [0, 5, 16].map(|at| (word >> at & 31) as usize);
        let of = |cpu: &Cpu, n: usize| cpu.x.get(n).copied().unwrap_or(0);
        let place = |cpu: &Cpu, unit: u32, bytes: usize| {
            let at = of(cpu, n) - WINDOW_AT + u64::from((word >> 10 & 0xfff) * unit);
            let mut value = [0; 16];
            value[..bytes].copy_from_slice(&self.memory[at as usize..][..bytes]);
            u128::from_le_bytes(value)
        };
        let by_mask = |mask: u32| word & mask;
        let to = if word == NOP {
            return Some(1);
        } else if by_mask(0xffc0_0000) == 0x3dc0_0000 {
            let value = place(cpu, 16, 16);
            cpu.v[d] = [value as u64, (value >> 64) as u64];
            return Some(1);
        } else if by_mask(0xffc0_0000) == 0xf940_0000 {
            place(cpu, 8, 8) as u64
        } else if by_mask(0xffc0_0000) == 0xb940_0000 {
            place(cpu, 4, 4) as u64
        } else if by_mask(0xffc0_fc00) == 0xd340_fc00 {
            of(cpu, n) >> (word >> 16 & 63)
        } else if by_mask(0xffe0_fc00) == 0x5300_7c00 {
            u64::from(of(cpu, n) as u32 >> (word >> 16 & 31))
        } else if by_mask(0xffe0_fc00) == 0x4ee0_8400 {
            let [a, b] = [cpu.v[n], cpu.v[m]];
            cpu.v[d] = [a[0].wrapping_add(b[0]), a[1].wrapping_add(b[1])];
            return Some(1);
        } else if by_mask(0xffff_fc00) == 0x0e20_5800 {
            let bytes = cpu.v[n][0].to_le_bytes();
            let ones = bytes.map(|byte| byte.count_ones() as u8);
            cpu.v[d] = [u64::from_le_bytes(ones), 0];
            return Some(1);
        } else if matches!(by_mask(0xffff_fc00), 0x0e31_b800 | 0x2e30_3800) {
            let bytes = cpu.v[n][0].to_le_bytes();
            let sum: u64 = bytes.into_iter().map(u64::from).sum();
            let ones = if word >> 29 & 1 != 0 { 0xffff } else { 0xff };
            cpu.v[d] = [sum & ones, 0];
            return Some(1);
        } else if by_mask(0xffe0_fc00) == 0x8b00_0000 {
            of(cpu, n).wrapping_add(of(cpu, m))
        } else if by_mask(0xffe0_fc00) == 0x8a00_0000 {
            of(cpu, n) & of(cpu, m)
        } else if by_mask(0xffc0_0000) == 0x9100_0000 {
            of(cpu, n).wrapping_add(u64::from(word >> 10 & 0xfff))
        } else if by_mask(0xffc0_0000) == 0xd100_0000 {
            of(cpu, n).wrapping_sub(u64::from(word >> 10 & 0xfff))
        } else if by_mask(0xffff_fc00) == 0x9240_0000 | 60 << 16 | 5 << 10 {
            of(cpu, n) & 0x3f0
        } else if word == READ_FPSR {
            cpu.fpsr().into()
        } else if word == CLEAR_FPSR {
            cpu.set_fpsr(0);
            return Some(1);
        } else if by_mask(0xffff_ffe0) == set_fpcr(0) {
            cpu.fpcr = of(cpu, d) as u32;
            return Some(1);
        } else if by_mask(0xbfe0_fc00) == 0xba00_0000 {
            let a = of(cpu, n);
            let b = if word >> 30 & 1 != 0 {
                !of(cpu, m)
            } else {
                of(cpu, m)
            };
            let carry = to_arm(FlagsAt::Saved, cpu.flags, 0) >> 29 & 1;
            let whole = u128::from(a) + u128::from(b) + u128::from(carry);
            let sum = whole as u64;
            let nzcv = ((sum >> 63) as u32) << 31
                | u32::from(sum == 0) << 30
                | u32::from(whole >> 64 != 0) << 29
                | ((((a ^ sum) & (b ^ sum)) >> 63) as u32) << 28;
            cpu.flags = Flags::from_arm(nzcv);
            sum
        } else if by_mask(0xff00_0000) == 0x3600_0000 {
            let is_zero = of(cpu, d) >> (word >> 19 & 31) & 1 == 0;
            return Some(if is_zero {
                (word >> 5 & 0x3fff) as isize
            } else {
                1
            });
        } else if by_mask(0xff00_0000) == 0xb500_0000 {
            let by = (word << 8) as i32 >> 13;
            return Some(if of(cpu, d) != 0 { by as isize } else { 1 });
        } else {
            return None;
        };
        if let Some(x) = cpu.x.get_mut(d) {
            *x = to;
        }
        Some(1)
    }

    /// Runs it, and says what is wrong.
    fn run(&self, tester: &mut Tester<Pupil>, by: Option<Disturbance>) -> Option<String> {
        let trace = self.trace();
        let (mut now, mut bytes) = (self.before, self.memory.clone());
        let mut window = Window {
            at: WINDOW_AT,
            bytes: &mut bytes,
        };
        let mut wrong = None;
        let outcome = if let Some(by) = by {
            let mut seen = |state: &mut State, _: &[u8; WINDOW_BYTES]| {
                if wrong.is_none() {
                    wrong = between(&trace, state);
                }
            };
            tester.run_disturbed(&self.words, &mut now, &mut window, by, &mut seen)
        } else {
            tester.run(&self.words, &mut now, &mut window)
        };
        if let Some(wrong) = wrong {
            return Some(format!("interrupted at {wrong}"));
        }
        let end = trace.last()?;
        if outcome != Outcome::Done {
            return Some(format!("{outcome:x?}"));
        }
        let unlike = unlike(&end.state, &now, end.loose, 0);
        (!unlike.is_empty()).then(|| format!("at the end{unlike}"))
    }

    fn tell(&self) -> String {
        let mut text = String::new();
        for (at, &word) in self.words.iter().enumerate() {
            text += &format!("  {at:3} {word:08x} {}\n", decode(word));
        }
        let State {
            fpcr, fpsr, nzcv, ..
        } = self.before;
        let modes = [MODES, OTHER_MODES].map(|n| self.before.x[n as usize]);
        let turns = self.before.x[LEFT as usize];
        text + &format!("  fpcr {fpcr:x} {modes:x?} fpsr {fpsr:x} nzcv {nzcv:x}, {turns} turns\n")
    }
}

/// How a state differs, but for these bits of FPSR, and for those that may be there already.
fn unlike(right: &State, now: &State, loose: u32, early: u32) -> String {
    let mut text = String::new();
    let general = (0..31).filter(|&n| {
        // FPSR as it was read, before what is loose is taken out.
        let is_told = n == TELLS as usize;
        let loose = if is_told { u64::from(loose) } else { 0 };
        (right.x[n] ^ now.x[n]) & !loose != 0
    });
    general.for_each(|n| text += &format!(" x{n} {:x} not {:x}", now.x[n], right.x[n]));
    let vectors = (0..32).filter(|&n| right.v[n] != now.v[n]);
    vectors.for_each(|n| text += &format!(" v{n} {:x} not {:x}", now.v[n], right.v[n]));
    let told = now.fpsr & !(early & !right.fpsr);
    for (name, right, now) in [
        ("fpsr", right.fpsr & !loose, told & !loose),
        ("fpcr", right.fpcr, now.fpcr),
        ("nzcv", right.nzcv, now.nzcv),
        ("pc", right.pc as u32, now.pc as u32),
    ] {
        if right != now {
            text += &format!(" {name} {now:x} not {right:x}");
        }
    }
    text
}

/// Whether a state at an interrupt is one in front of a word, but for NZCV that nobody may read. An instruction that was interrupted may
/// have told of its exceptions already.
fn between(trace: &[Moment], state: &State) -> Option<String> {
    let mut nearest: Option<String> = None;
    for (at, moment) in trace.iter().enumerate() {
        if moment.state.pc != state.pc {
            continue;
        }
        let next = trace.get(at + 1).unwrap_or(moment);
        let state = State {
            nzcv: moment.state.nzcv,
            ..*state
        };
        let unlike = unlike(&moment.state, &state, next.loose, next.state.fpsr);
        if unlike.is_empty() {
            return None;
        }
        if nearest.as_ref().is_none_or(|it| it.len() > unlike.len()) {
            nearest = Some(unlike);
        }
    }
    let word = state.pc.wrapping_sub(CODE_AT) / 4;
    Some(format!("word {word}{}", nearest.unwrap_or_default()))
}

/// The translator, which may be told that some words have met such numbers.
struct Pupil {
    translator: Translator,
    is_told: Cell<bool>,
}

impl Translate for Pupil {
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        ctx: Ctx,
        hints: &Hints<'_>,
        peek: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool {
        let mut tagged = hints.tagged.to_vec();
        if self.is_told.get() {
            // Not all: a word that hasn't stands beside one that has.
            let learns = |&at: &u16| {
                let word = words[usize::from(at)];
                let mix = (word ^ u32::from(at)).wrapping_mul(0x9e37_79b9) >> 30;
                super::super::learns(word) && mix != 0
            };
            tagged.extend((0..words.len() as u16).filter(learns));
            tagged.sort_unstable();
            tagged.dedup();
        }
        let hints = Hints {
            tagged: &tagged,
            ..*hints
        };
        self.translator
            .translate(words, entry, ctx, &hints, peek, out)
    }

    fn goes_on(&self, word: u32, ctx: Ctx) -> bool {
        self.translator.goes_on(word, ctx)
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

/// The loop with NOPs for the words that it is wrong without, if `wrong` says so of it.
fn smaller(mut its: Loop, mut wrong: impl FnMut(&Loop) -> bool) -> Loop {
    // What makes the turns stays.
    let last = its.words.len().saturating_sub(4);
    for at in 1..last {
        let word = core::mem::replace(&mut its.words[at], NOP);
        if !wrong(&its) {
            its.words[at] = word;
        }
    }
    its
}

/// One program in all ways. What is wrong, if anything is.
fn examine(
    tester: &mut Tester<Pupil>,
    number: u64,
    likely: &[&Vec<u32>],
    all: &[&Vec<u32>],
) -> Option<String> {
    /// More than it takes, as half of the numbers are such at most.
    const MANY: u64 = 250;
    let mut random = Random(number.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut its = Loop::new(&mut random, likely, all);
    let learns = number % 8 == 0;
    tester.translator().is_told.set(!learns);
    let mut left = MANY;
    let lessons = if learns { 1 } else { 0 };
    for round in 0..lessons + 5 {
        if round != 0 {
            (its.memory, its.before) = Loop::numbers(&mut random, &its.words);
            left = 1 + random.below(6);
        } else if !learns {
            left = 1 + random.below(12);
        }
        its.before.x[LEFT as usize] = left;
        let by = match random.below(4) {
            _ if round < lessons + 1 => None,
            0 => Some(Disturbance::Interrupts(1 + 2 * random.below(3) as u32)),
            _ => {
                let most = 1 << (3 + random.below(8));
                Some(Disturbance::Interrupt(random.below(most) as u32))
            }
        };
        let Some(wrong) = its.run(tester, by) else {
            continue;
        };
        let mut told = format!("program {number}, round {round}, {by:x?}, {wrong}\n");
        told += &its.tell();
        let least = smaller(its, |its| its.run(tester, by).is_some());
        let still = least.run(tester, by).unwrap_or_default();
        return Some(told + &format!(" and without what it needs not, {still}\n{}", least.tell()));
    }
    None
}

fn from_environment(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// The random programs come by one of these once in thousands: a number that FRINT32X rounds out of reach though it is below the limit.
#[test]
fn a_number_next_to_the_limit_is_rounded_to_it_whatever_was_learnt() {
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let forms = forms();
    let words = forms
        .iter()
        .filter(|(name, _)| name.starts_with("frint32"))
        .flat_map(|(_, words)| words)
        .filter(|&&word| matches!(decode(word), Inst::Fp1 { size: Size::D, .. }));
    let plan = Plan::new(Features::default());
    let pupil = Pupil {
        translator: Translator::new(plan.clone()),
        is_told: Cell::new(false),
    };
    let mut tester = Tester::new(pupil, plan).unwrap();
    let mut tried = 0;
    for &word in words {
        // Not every place is told.
        for (is_told, place) in [false, true]
            .map(|told| [0, 1, 2, 3].map(|at| (told, at)))
            .as_flattened()
        {
            tester.translator().is_told.set(*is_told);
            let mut its = Loop {
                words: vec![NOP; *place],
                before: State {
                    x: [0; 31],
                    sp: 0,
                    pc: CODE_AT,
                    nzcv: 0,
                    v: [0; 32],
                    fpcr: 0,
                    fpsr: 0,
                },
                memory: Box::new([0; WINDOW_BYTES]),
            };
            its.words.push(word | 1 << 5 | 2);
            for (rounding, behind) in (0..4).flat_map(|by| [0.25, 0.5, 0.75].map(|it| (by, it))) {
                for sign in [1.0, -1.0] {
                    let number = sign * (f64::from(i32::MAX) + behind);
                    its.before.fpcr = rounding << 22;
                    its.before.v[1] = number.to_bits().into();
                    let wrong = its.run(&mut tester, None);
                    assert!(
                        wrong.is_none(),
                        "{number}, {}{}",
                        its.tell(),
                        wrong.unwrap()
                    );
                    tried += 1;
                }
            }
        }
    }
    // FRINT32X and FRINT32Z.
    assert_eq!(tried, 2 * 8 * 24);
}

/// A comparison on a condition that the runtime does, as one number is denormal, when the code has compared already: that has the condition
/// still to see. The random programs met it once in millions.
#[test]
fn a_comparison_that_has_learnt_of_nans_keeps_the_flags_it_goes_by_until_all_is_looked_at() {
    const FZ: u32 = 1 << 24;
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut kinds = vec![Features::default(), run_user::features()];
    if is_x86_feature_detected!("avx512vl") {
        kinds.push(Features::AVX512);
    }
    let of = |size: Size| -> [u64; 4] {
        match size {
            // One, a denormal number, a quiet NaN and a signaling one.
            Size::S => [0x3f80_0000, 1, 0x7fc0_0000, 0x7f80_0001],
            _ => [0x3ff0 << 48, 1, 0x7ff8 << 48, 0x7ff0 << 48 | 1],
        }
    };
    let (mut tried, mut wrong) = (0, String::new());
    for features in kinds {
        let plan = Plan::new(features);
        let pupil = Pupil {
            translator: Translator::new(plan.clone()),
            is_told: Cell::new(true),
        };
        let mut tester = Tester::new(pupil, plan).unwrap();
        for (size, double) in [(Size::S, 0), (Size::D, 1 << 22)] {
            // FCMP D4, D5, or ADCS XZR, X0, X1, and then FCCMPE or FCCMP D6, D7, #4, by any condition.
            for (first, form) in [0x1e65_2080, 0xba01_001f]
                .into_iter()
                .flat_map(|first| [0x1e20_0410, 0x1e20_0400].map(|form| (first, form)))
            {
                for cond in 0..15 {
                    let word = form | double | 7 << 16 | cond << 12 | 6 << 5 | 4;
                    for (at, [n, m]) in (0..4).flat_map(|at| {
                        let pairs = (0..16).map(|n| [of(size)[n / 4], of(size)[n % 4]]);
                        pairs.map(move |pair| (at, pair))
                    }) {
                        // Not every place is told. What reads the flags wants them in EFLAGS or in memory.
                        let mut words = vec![NOP; at];
                        words.extend([first, word, 0xba1f_037b]);
                        let mut v = [0; 32];
                        (v[4], v[5], v[6], v[7]) = (1_u128 << 62, 1_u128 << 62, n.into(), m.into());
                        let its = Loop {
                            words,
                            before: State {
                                x: [0; 31],
                                sp: 0,
                                pc: CODE_AT,
                                nzcv: 0,
                                v,
                                fpcr: FZ,
                                fpsr: 0,
                            },
                            memory: Box::new([0; WINDOW_BYTES]),
                        };
                        // And an interrupt at each of the host's instructions, in code of its own behind it and in the same.
                        let by = [
                            None,
                            Some(Disturbance::Interrupts(1)),
                            Some(Disturbance::Interrupts(2)),
                        ];
                        let most = if at == 0 { by.len() } else { 1 };
                        for by in &by[..most] {
                            tried += 1;
                            if let Some(why) = its.run(&mut tester, *by)
                                && wrong.is_empty()
                            {
                                wrong = format!(
                                    "{features:?}, {by:?}: {why}\n{}{n:x} {m:x}",
                                    its.tell()
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
    assert!(tried >= 2 * 2 * 4 * 15 * 64);
}

#[test]
fn loops_over_numbers_that_ask_for_help_give_what_arm_arithmetic_gives() {
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (scalar, vector) = (forms(), vector_forms());
    let of = |test: fn(&str) -> bool| -> Vec<&Vec<u32>> {
        let forms = scalar.iter().chain(&vector);
        forms
            .filter(|(name, _)| test(name))
            .map(|(_, words)| words)
            .collect()
    };
    let (likely, all) = (of(is_likely), of(|_| true));
    assert!(likely.len() > 60 && all.len() > 250);
    let first = from_environment("LEARNT_FIRST").unwrap_or(0);
    let many = from_environment("LEARNT").unwrap_or(1200);
    let mut kinds = vec![Features::default(), run_user::features()];
    if is_x86_feature_detected!("avx512vl") {
        kinds.push(Features::AVX512);
    }
    let mut wrong = 0;
    for (kind, &features) in (0..).zip(&kinds) {
        let plan = Plan::new(features);
        let pupil = Pupil {
            translator: Translator::new(plan.clone()),
            is_told: Cell::new(false),
        };
        let mut tester = Tester::new(pupil, plan).unwrap();
        let numbers = first..first + many;
        for number in numbers.filter(|number| number / 8 % kinds.len() as u64 == kind) {
            if let Some(told) = examine(&mut tester, number, &likely, &all) {
                println!("{features:?}: {told}");
                wrong += 1;
                assert!(wrong < 8, "enough, at program {number}");
            }
        }
    }
    println!("{many} programs from {first} on, for {kinds:?}, {wrong} wrong");
    assert_eq!(wrong, 0);
}
