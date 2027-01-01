//! The instructions of `src/integer.rs` against a plain model of them in Rust, with every combination of
//! registers that have homes in the host's, that have none, and that are the same one.
#![cfg(target_arch = "x86_64")]

use a64::{BitfieldOp, Cond, Extend, Inst, LogicOp, MovOp, Reg, SelOp, Shift, UnaryOp, decode};
use a64_tests::random::Random;
use a64_tests::{CODE_AT, Machine, Outcome, State, WINDOW_AT, WINDOW_BYTES, Window};
use by_hand::Translator;
use run_user::{Error, Tester};
use runtime::NoPeek;
use state::{Features, Plan};
use unit::{Ctx, Unit};
use xlate::{Request, translate};

/// The first four have homes in the plan, the next two have none; 31 is SP or ZR.
const REGISTERS: [u32; 7] = [0, 1, 19, 20, 5, 17, 31];
/// `cmp x0, x0`: behind it, nobody reads the flags from before.
const COMPARE: u32 = 0xeb00_001f;

/// By their numbers.
const CONDITIONS: [Cond; 14] = {
    use Cond::{Cc, Cs, Eq, Ge, Gt, Hi, Le, Ls, Lt, Mi, Ne, Pl, Vc, Vs};
    [Eq, Ne, Cs, Cc, Mi, Pl, Vs, Vc, Hi, Ls, Ge, Lt, Gt, Le]
};

/// Encodings by their fixed bits, and the bits that are free. What they give that is reserved is left
/// out.
const FORMS: [(&str, u32, u32); 18] = [
    ("add, sub immediate", 0x1100_0000, 0xe07f_ffff),
    ("add, sub shifted", 0x0b00_0000, 0xe0df_ffff),
    ("add, sub extended", 0x0b20_0000, 0xe01f_ffff),
    ("adc, sbc", 0x1a00_0000, 0xe01f_03ff),
    ("logic immediate", 0x1200_0000, 0xe07f_ffff),
    ("logic shifted", 0x0a00_0000, 0xe0ff_ffff),
    ("movn, movz, movk", 0x1280_0000, 0xe07f_ffff),
    ("bitfields", 0x1300_0000, 0xe07f_ffff),
    ("bitfields, a few bits up", 0x1300_0000, 0xe043_ffff),
    ("extr", 0x1380_0000, 0x805f_ffff),
    ("shift by register", 0x1ac0_2000, 0x801f_0fff),
    ("divide", 0x1ac0_0800, 0x801f_07ff),
    ("madd, msub", 0x1b00_0000, 0x801f_ffff),
    ("smaddl, umaddl", 0x9b20_0000, 0x009f_ffff),
    ("smulh, umulh", 0x9b40_7c00, 0x009f_03ff),
    ("one operand", 0x5ac0_0000, 0x8000_1fff),
    ("select", 0x1a80_0000, 0xe01f_f7ff),
    ("compare if", 0x3a40_0000, 0xc01f_fbef),
];

#[derive(Clone, Copy)]
struct Model {
    x: [u64; 31],
    sp: u64,
    nzcv: u32,
}

fn cut(sf: bool, value: u64) -> u64 {
    if sf { value } else { value & 0xffff_ffff }
}

fn signed(sf: bool, value: u64) -> i64 {
    if sf {
        value as i64
    } else {
        i64::from(value as i32)
    }
}

fn holds(cond: Cond, nzcv: u32) -> bool {
    let [n, z, c, v] = [3, 2, 1, 0].map(|bit| nzcv >> bit & 1 != 0);
    let is = match cond as u32 / 2 {
        0 => z,
        1 => c,
        2 => n,
        3 => v,
        4 => c && !z,
        5 => n == v,
        6 => n == v && !z,
        _ => return true,
    };
    is != (cond as u32 % 2 == 1)
}

fn shifted(sf: bool, value: u64, shift: Shift, by: u32) -> u64 {
    let (value, size) = (cut(sf, value), if sf { 64 } else { 32 });
    let by = by % size;
    cut(
        sf,
        match shift {
            Shift::Lsl => value << by,
            Shift::Lsr => value >> by,
            Shift::Asr => (signed(sf, value) >> by) as u64,
            Shift::Ror if by == 0 => value,
            Shift::Ror => value >> by | value << (size - by),
        },
    )
}

fn extended(value: u64, ext: Extend) -> u64 {
    match ext {
        Extend::Uxtb => value & 0xff,
        Extend::Uxth => value & 0xffff,
        Extend::Uxtw => value & 0xffff_ffff,
        Extend::Uxtx | Extend::Sxtx => value,
        Extend::Sxtb => i64::from(value as i8) as u64,
        Extend::Sxth => i64::from(value as i16) as u64,
        Extend::Sxtw => i64::from(value as i32) as u64,
    }
}

/// `a + b + carry`, and its NZCV.
fn sum(sf: bool, a: u64, b: u64, carry: bool) -> (u64, u32) {
    let (a, b) = (cut(sf, a), cut(sf, b));
    let whole = u128::from(a) + u128::from(b) + u128::from(carry);
    let exact = i128::from(signed(sf, a)) + i128::from(signed(sf, b)) + i128::from(carry);
    let result = cut(sf, whole as u64);
    let nzcv = u32::from(signed(sf, result) < 0) << 3
        | u32::from(result == 0) << 2
        | u32::from(whole != u128::from(result)) << 1
        | u32::from(exact != i128::from(signed(sf, result)));
    (result, nzcv)
}

impl Model {
    fn get(&self, register: Reg) -> u64 {
        match register {
            Reg::SP => self.sp,
            Reg::ZR => 0,
            Reg(n) => self.x[usize::from(n)],
        }
    }

    fn set(&mut self, register: Reg, value: u64) {
        match register {
            Reg::SP => self.sp = value,
            Reg::ZR => {}
            Reg(n) => self.x[usize::from(n)] = value,
        }
    }

    fn add(&mut self, sf: bool, sub: bool, s: bool, rd: Reg, n: u64, m: u64) {
        let (result, nzcv) = sum(sf, n, if sub { !m } else { m }, sub);
        self.set(rd, result);
        if s {
            self.nzcv = nzcv;
        }
    }

    fn logic(&mut self, sf: bool, op: LogicOp, rd: Reg, n: u64, m: u64) {
        let result = cut(
            sf,
            match op {
                LogicOp::And | LogicOp::Ands => n & m,
                LogicOp::Orr => n | m,
                LogicOp::Eor => n ^ m,
            },
        );
        self.set(rd, result);
        if op == LogicOp::Ands {
            let negative = signed(sf, result) < 0;
            self.nzcv = u32::from(negative) << 3 | u32::from(result == 0) << 2;
        }
    }

    /// False if the model has no such instruction.
    fn step(&mut self, inst: &Inst) -> bool {
        let compare_if = |model: &mut Self, sf, sub, n, m, nzcv, cond| {
            if holds(cond, model.nzcv) {
                model.add(sf, sub, true, Reg::ZR, n, m);
            } else {
                model.nzcv = u32::from(nzcv);
            }
        };
        match *inst {
            Inst::AddSubImm {
                sf,
                sub,
                s,
                rd,
                rn,
                imm,
            } => self.add(sf, sub, s, rd, self.get(rn), imm.into()),
            Inst::AddSubReg {
                sf,
                sub,
                s,
                rd,
                rn,
                rm,
                shift,
                amount,
            } => {
                let m = shifted(sf, self.get(rm), shift, amount.into());
                self.add(sf, sub, s, rd, self.get(rn), m);
            }
            Inst::AddSubExt {
                sf,
                sub,
                s,
                rd,
                rn,
                rm,
                ext,
                amount,
            } => {
                let m = extended(self.get(rm), ext) << amount;
                self.add(sf, sub, s, rd, self.get(rn), m);
            }
            Inst::AddSubCarry {
                sf,
                sub,
                s,
                rd,
                rn,
                rm,
            } => {
                let m = self.get(rm);
                let carry = self.nzcv & 2 != 0;
                let (result, nzcv) = sum(sf, self.get(rn), if sub { !m } else { m }, carry);
                self.set(rd, result);
                if s {
                    self.nzcv = nzcv;
                }
            }
            Inst::LogicImm {
                sf,
                op,
                rd,
                rn,
                imm,
            } => self.logic(sf, op, rd, self.get(rn), imm),
            Inst::LogicReg {
                sf,
                op,
                invert,
                rd,
                rn,
                rm,
                shift,
                amount,
            } => {
                let m = shifted(sf, self.get(rm), shift, amount.into());
                self.logic(sf, op, rd, self.get(rn), if invert { !m } else { m });
            }
            Inst::MovWide {
                sf,
                op,
                rd,
                imm,
                shift,
            } => {
                let imm = u64::from(imm) << shift;
                let value = match op {
                    MovOp::Movz => imm,
                    MovOp::Movn => !imm,
                    MovOp::Movk => self.get(rd) & !(0xffff << shift) | imm,
                };
                self.set(rd, cut(sf, value));
            }
            Inst::Bitfield {
                sf,
                op,
                rd,
                rn,
                immr,
                imms,
            } => {
                let size = if sf { 64 } else { 32 };
                let (r, s) = (u32::from(immr), u32::from(imms));
                let (length, from, place) = if s >= r {
                    (s - r + 1, r, 0)
                } else {
                    (s + 1, 0, size - r)
                };
                let ones = u64::MAX >> (64 - length);
                let part = cut(sf, self.get(rn)) >> from & ones;
                let value = match op {
                    BitfieldOp::Ubfm => part << place,
                    BitfieldOp::Bfm => self.get(rd) & !(ones << place) | part << place,
                    BitfieldOp::Sbfm => {
                        (((part << (64 - length)) as i64 >> (64 - length)) << place) as u64
                    }
                };
                self.set(rd, cut(sf, value));
            }
            Inst::Extr {
                sf,
                rd,
                rn,
                rm,
                lsb,
            } => {
                let (n, m) = (cut(sf, self.get(rn)), cut(sf, self.get(rm)));
                let pair = u128::from(n) << if sf { 64 } else { 32 } | u128::from(m);
                self.set(rd, cut(sf, (pair >> lsb) as u64));
            }
            Inst::ShiftReg { sf, op, rd, rn, rm } => {
                let by = self.get(rm) as u32 % 64;
                self.set(rd, shifted(sf, self.get(rn), op, by));
            }
            Inst::Div {
                sf,
                signed: with_sign,
                rd,
                rn,
                rm,
            } => {
                let (n, m) = (cut(sf, self.get(rn)), cut(sf, self.get(rm)));
                let value = if m == 0 {
                    0
                } else if with_sign {
                    signed(sf, n).wrapping_div(signed(sf, m)) as u64
                } else {
                    n / m
                };
                self.set(rd, cut(sf, value));
            }
            Inst::MulAdd {
                sf,
                sub,
                rd,
                rn,
                rm,
                ra,
            } => {
                let product = self.get(rn).wrapping_mul(self.get(rm));
                self.accumulate(sf, sub, rd, ra, product);
            }
            Inst::MulAddLong {
                signed: with_sign,
                sub,
                rd,
                rn,
                rm,
                ra,
            } => {
                let [n, m] = [rn, rm].map(|register| {
                    let value = cut(false, self.get(register));
                    if with_sign {
                        signed(false, value) as u64
                    } else {
                        value
                    }
                });
                self.accumulate(true, sub, rd, ra, n.wrapping_mul(m));
            }
            Inst::MulHigh {
                signed: with_sign,
                rd,
                rn,
                rm,
            } => {
                let (n, m) = (self.get(rn), self.get(rm));
                let product = if with_sign {
                    (i128::from(n as i64) * i128::from(m as i64)) as u128
                } else {
                    u128::from(n) * u128::from(m)
                };
                self.set(rd, (product >> 64) as u64);
            }
            Inst::Unary { sf, op, rd, rn } => {
                let n = cut(sf, self.get(rn));
                let extra = if sf { 0 } else { 32 };
                let value = match op {
                    UnaryOp::Rbit => n.reverse_bits() >> extra,
                    UnaryOp::Rev => n.swap_bytes() >> extra,
                    UnaryOp::Rev16 => {
                        (n >> 8 & 0x00ff_00ff_00ff_00ff) | (n & 0x00ff_00ff_00ff_00ff) << 8
                    }
                    UnaryOp::Rev32 => n.swap_bytes().rotate_left(32),
                    UnaryOp::Clz => u64::from(n.leading_zeros() - extra),
                    UnaryOp::Cls => {
                        let top = signed(sf, n);
                        u64::from((top ^ top >> 63).leading_zeros() - extra - 1)
                    }
                    _ => return false,
                };
                self.set(rd, cut(sf, value));
            }
            Inst::CondSel {
                sf,
                op,
                rd,
                rn,
                rm,
                cond,
            } => {
                let m = self.get(rm);
                let value = if holds(cond, self.nzcv) {
                    self.get(rn)
                } else {
                    match op {
                        SelOp::Csel => m,
                        SelOp::Csinc => m.wrapping_add(1),
                        SelOp::Csinv => !m,
                        SelOp::Csneg => m.wrapping_neg(),
                    }
                };
                self.set(rd, cut(sf, value));
            }
            Inst::CondCmpReg {
                sf,
                sub,
                rn,
                rm,
                nzcv,
                cond,
            } => compare_if(self, sf, sub, self.get(rn), self.get(rm), nzcv, cond),
            Inst::CondCmpImm {
                sf,
                sub,
                rn,
                imm,
                nzcv,
                cond,
            } => compare_if(self, sf, sub, self.get(rn), imm.into(), nzcv, cond),
            _ => return false,
        }
        true
    }

    fn accumulate(&mut self, sf: bool, sub: bool, rd: Reg, ra: Reg, product: u64) {
        let a = self.get(ra);
        let value = if sub {
            a.wrapping_sub(product)
        } else {
            a.wrapping_add(product)
        };
        self.set(rd, cut(sf, value));
    }
}

/// Numbers with much that is the same, small ones, and any.
fn number(random: &mut Random) -> u64 {
    match random.below(8) {
        0 => 0,
        1 => u64::MAX,
        2 => 1 << random.below(64),
        3 => u64::from(random.word()),
        4 => random.below(70),
        5 => ((1 << 63) - 1) >> (random.below(2) * 32),
        _ => random.bits(),
    }
}

/// The registers of the tests: four that have homes in the plan, two that have none, and SP or ZR.
fn register(random: &mut Random) -> u32 {
    REGISTERS[random.below(7) as usize]
}

/// Runs programs and compares what they leave with the model's.
struct Both {
    tester: Tester<Translator>,
    memory: Box<[u8; WINDOW_BYTES]>,
    runs: usize,
}

impl Both {
    fn new() -> Result<Both, Error> {
        let plan = Plan::new(Features::default());
        let homes = REGISTERS.map(|n| matches!(plan.map.x[n as usize], unit::Home::Reg(_)));
        assert_eq!(homes, [true, true, true, true, false, false, true]);
        Ok(Both {
            tester: Tester::new(Translator::new(plan.clone()), plan)?,
            memory: Box::new([0; WINDOW_BYTES]),
            runs: 0,
        })
    }

    /// One in 16 is run again, interrupted after one more host instruction each time.
    fn check(&mut self, words: &[u32], from: &Model, to: &Model) {
        self.runs += 1;
        self.once(words, from, to);
        if self.runs.is_multiple_of(16) {
            for instructions in 1.. {
                self.tester.interrupt_after(instructions);
                self.once(words, from, to);
                if !self.tester.was_interrupted() {
                    break;
                }
            }
        }
    }

    fn once(&mut self, words: &[u32], from: &Model, to: &Model) {
        let mut state = State {
            x: from.x,
            sp: from.sp,
            pc: CODE_AT,
            nzcv: from.nzcv << 28,
            v: [0; 32],
            fpcr: 0,
            fpsr: 0,
        };
        let mut window = Window {
            at: WINDOW_AT,
            bytes: &mut self.memory,
        };
        let outcome = self.tester.run(words, &mut state, &mut window);
        let text = || {
            words
                .iter()
                .map(|&w| format!("{}; ", decode(w)))
                .collect::<String>()
        };
        assert_eq!(outcome, Outcome::Done, "{}", text());
        assert_eq!(
            (state.x, state.sp, state.nzcv >> 28),
            (to.x, to.sp, to.nzcv),
            "{}({words:08x?}) from {:x?} sp {:x} nzcv {:x}",
            text(),
            from.x,
            from.sp,
            from.nzcv,
        );
    }
}

fn start(random: &mut Random) -> Model {
    let mut model = Model {
        x: [0; 31],
        sp: number(random),
        nzcv: random.below(16) as u32,
    };
    model.x.fill_with(|| number(random));
    model
}

#[test]
fn whatever_the_registers_an_instruction_does_what_the_model_does() {
    let mut both = Both::new().unwrap();
    let mut random = Random(1);
    for (name, fixed, free) in FORMS {
        let mut done = 0;
        for _ in 0..4000 {
            let mut word = random.word() & free;
            for at in [0, 5, 16, 10] {
                let bits = 31 << at;
                let is_register = at != 10 || matches!(name, "madd, msub" | "smaddl, umaddl");
                if free & bits == bits && is_register {
                    word = word & !bits | register(&mut random) << at;
                }
            }
            let word = word | fixed;
            let from = start(&mut random);
            let mut to = from;
            if to.step(&decode(word)) {
                // The end of a unit reads the flags, and a comparison does not.
                both.check(&[word], &from, &to);
                to.nzcv = 0b0110;
                both.check(&[word, COMPARE], &from, &to);
                done += 1;
            }
        }
        assert!(done > 500, "{name}: {done} that are not reserved");
    }
}

/// The forms of products and of EXTR, by the names in `FORMS`.
fn products(random: &mut Random, high: bool) -> u32 {
    const MUL: u32 = 0x9b00_7c00;
    const UMULH: u32 = 0x9bc0_7c00;
    const SMULH: u32 = 0x9b40_7c00;
    const ANY: [u32; 8] = [
        MUL,
        0x9b00_0000,
        0x9b00_8000,
        0x1b00_0000,
        0x1b00_8000,
        0x9b20_0000,
        0x9ba0_8000,
        0x93c0_0000,
    ];
    if high {
        return [MUL, UMULH, SMULH][random.below(3) as usize];
    }
    let word = ANY[random.below(8) as usize];
    let third = match word {
        MUL => 0,
        0x93c0_0000 => random.below(64) as u32,
        _ => register(random),
    };
    word | third << 10
}

/// As in long products and sums, where the carry has to come over what lies in between.
#[test]
fn a_product_or_a_field_between_two_sums_leaves_the_carry() {
    const ADDS: u32 = 0xab00_0000;
    const ADCS: u32 = 0xba00_0000;
    let mut both = Both::new().unwrap();
    let mut random = Random(7);
    for _ in 0..20_000 {
        let mut three = |word: u32| {
            let [d, n, m] = [(); 3].map(|()| register(&mut random));
            word | d | n << 5 | m << 16
        };
        let (first, last) = (three(ADDS), three(ADCS));
        let between = [(); 2].map(|()| {
            let word = products(&mut random, false);
            let [d, n, m] = [(); 3].map(|()| register(&mut random));
            word | d | n << 5 | m << 16
        });
        let words = [first, between[0], between[1], last];
        let from = start(&mut random);
        let mut to = from;
        assert!(
            words.iter().all(|&word| to.step(&decode(word))),
            "{words:x?}"
        );
        both.check(&words, &from, &to);
    }
}

#[test]
fn both_halves_of_a_product_are_those_that_each_instruction_gives() {
    let mut both = Both::new().unwrap();
    let mut random = Random(11);
    for _ in 0..20_000 {
        let [n, m] = [(); 2].map(|()| register(&mut random));
        let words = [(); 2].map(|()| {
            let (n, m) = if random.below(4) == 0 { (m, n) } else { (n, m) };
            products(&mut random, true) | register(&mut random) | n << 5 | m << 16
        });
        let from = start(&mut random);
        let mut to = from;
        assert!(
            words.iter().all(|&word| to.step(&decode(word))),
            "{words:x?}"
        );
        both.check(&words, &from, &to);
    }
}

#[test]
fn a_constant_made_in_parts_is_what_the_model_makes() {
    // A MOV of a mask, a MOVZ or a MOVN; then one that changes a part.
    const FIRST: [(u32, u32); 3] = [
        (0x3200_03e0, 0x807f_fc00),
        (0x5280_0000, 0x807f_ffe0),
        (0x1280_0000, 0x807f_ffe0),
    ];
    const PART: (u32, u32) = (0x7280_0000, 0x807f_ffe0);
    let mut both = Both::new().unwrap();
    let mut random = Random(3);
    let (mut done, mut entered) = (0, 0);
    for _ in 0..20000 {
        let from = start(&mut random);
        let mut to = from;
        let rd = register(&mut random);
        let wide = random.word() & 1 << 31;
        let mut words = Vec::new();
        for at in 0..1 + random.below(4) {
            let (fixed, free) = match FIRST.get(random.below(4) as usize) {
                Some(&first) if at == 0 => first,
                _ => PART,
            };
            let mut word = fixed | random.word() & free;
            // Now and then of the other width, or into another register.
            if random.below(8) != 0 {
                word = word & !(1 << 31) | wide;
            }
            let to = if random.below(8) != 0 {
                rd
            } else {
                register(&mut random)
            };
            words.push(word | to);
        }
        // Now and then a branch goes to one of them, by the lowest bit of X0.
        let first = match random.below(3) {
            0 => random.below(words.len() as u64) as usize,
            _ => 0,
        };
        let runs = if from.x[0] & 1 == 0 { first } else { 0 };
        if words[runs..].iter().all(|&word| to.step(&decode(word))) {
            if first != 0 {
                words.insert(0, 0x3600_0000 | (first as u32 + 1) << 5); // tbz x0, #0
                entered += u32::from(runs != 0);
            }
            both.check(&words, &from, &to);
            done += 1;
        }
    }
    assert!(done > 5000, "{done} that are not reserved");
    assert!(entered > 200, "{entered} that begin at a part");
}

/// The unit that begins with these words.
fn unit(words: &[u32]) -> Unit {
    let plan = Plan::new(Features::default());
    let request = Request {
        words,
        entry: 0,
        ctx: Ctx(0),
        tagged: &[],
        ends: &unit::Words::NONE,
        splits: &unit::Words::NONE,
        ways: None,
        plan: &plan,
        limit: 512,
    };
    let mut unit = Unit::default();
    translate(&request, &mut NoPeek, &mut unit);
    unit
}

/// How many instructions there store 16 bits of a constant into a register's place.
fn parts_stored(words: &[u32]) -> usize {
    // mov word ptr [rbp + a byte], imm16
    let store = [0x66, 0xc7, 0x45];
    let code = unit(words).code;
    code.windows(3).filter(|&bytes| bytes == store).count()
}

const RET: u32 = 0xd65f_03c0;

/// What signs, authenticates or calls the pointer in X0 with this register.
fn signers(with: u32) -> impl Iterator<Item = u32> {
    // PACIA, PACIB, PACDA, PACDB, AUTIA, AUTIB, AUTDA and AUTDB.
    let in_place = (0..8).map(move |which| 0xdac1_0000 | which << 10 | with << 5);
    // BRAA, BRAB, BLRAA and BLRAB.
    let branches = [0xd71f_0800, 0xd71f_0c00, 0xd73f_0800, 0xd73f_0c00];
    in_place.chain(branches.map(|word| word | with))
}

/// A load of the whole would have to wait for such a store.
#[test]
fn a_part_of_a_register_in_memory_is_stored_alone_only_where_nobody_reads_the_whole_soon() {
    const NOP: u32 = 0xd503_201f;
    let place = REGISTERS[4];
    let mask = 0xb200_f3e0 | place; // mov x, #0x5555555555555555
    let copy = 0xaa00_03e0 | place; // mov x, x0
    let read = 0x8b00_0000 | place << 5; // add x0, x, x0
    for at in 0..4 {
        let part = 0xf280_0020 | at << 21 | place; // movk x, #1, lsl #(16 * at)
        for words in [
            &[mask, part, read, RET][..],
            &[mask, NOP, part, read, RET],
            &[copy, part, NOP, NOP, read, RET],
            &[mask, NOP, part, NOP, part ^ 0x40, read, RET],
        ] {
            let last = words.len() - 3;
            assert_eq!(parts_stored(&words[last..]), 0, "part {at}");
            assert!(parts_stored(words) < 2, "part {at}");
        }
        assert_eq!(parts_stored(&[copy, part, copy, read, RET]), 1, "part {at}");
        assert_eq!(parts_stored(&[copy, part, RET]), 1, "part {at}");
        for sign in signers(place) {
            let words = [copy, part, sign, RET];
            assert_eq!(parts_stored(&words), 1, "part {at}, {}", decode(sign));
        }
    }
}

/// A debugger may write the register between the two, and an `eret` then goes on at the second.
#[test]
fn a_constant_that_an_earlier_instruction_began_is_not_entered_at_its_second_part() {
    const NOP: u32 = 0xd503_201f;
    let place = REGISTERS[4];
    let words = [
        0xb200_f3e0 | place,      // mov x, #0x5555555555555555
        NOP,                      // nop
        0xf280_0020 | place,      // movk x, #1
        0x8b00_0000 | place << 5, // add x0, x, x0
        RET,
    ];
    let unit = unit(&words);
    let may_enter = |word| unit.side.iter().any(|row| row.word == word && row.enter);
    assert!(may_enter(0) && may_enter(3));
    assert!(!may_enter(2));
}

/// Whether an address is a multiple of 16 is known where the code makes it, but only to who comes from there.
#[test]
fn a_pair_at_a_constant_address_is_loaded_without_a_test() {
    let load = |at: u32| 0xa940_0d42 | at << 15; // ldp x2, x3, [x10, #8 * at]
    let jumps = |unit: &Unit| {
        let pairs = unit.code.windows(2);
        pairs.filter(|&bytes| bytes == [0x0f, 0x85]).count() // jne
    };
    let tested = jumps(&unit(&[load(2), RET]));
    for low in [0x7280_u32, 0x7288] {
        for at in [2, 3] {
            let words = [
                0xd280_000a | low << 5, // movz x10, #low
                0xf2a2_468a,            // movk x10, #0x1234, lsl #16
                load(at),
                RET,
            ];
            let known = unit(&words);
            assert_eq!(jumps(&known) + 1, tested);
            assert!(known.side.iter().all(|row| row.word != 2 || !row.enter));
        }
    }
}

/// Who signs in earnest has to take the instruction out of `unread_modifier`, which the test above is about.
#[test]
fn what_a_pointer_is_signed_with_is_not_read() {
    for (one, other) in signers(REGISTERS[4]).zip(signers(REGISTERS[5])) {
        assert!(
            unit(&[one, RET]).code == unit(&[other, RET]).code,
            "{}",
            decode(one)
        );
    }
}

#[test]
fn comparisons_on_conditions_lead_a_branch_to_where_the_model_goes() {
    const MOVZ_X9: u32 = 0xd280_0009;
    let mut both = Both::new().unwrap();
    let mut random = Random(2);
    let mut taken = 0;
    for run in 0..20000 {
        let from = start(&mut random);
        let mut to = from;
        let mut words = Vec::new();
        for _ in 0..1 + random.below(4) {
            // CCMN or CCMP, of small constants so that they are equal at times.
            let word = 0x3a40_0000
                | random.word() & 0xc000_fc0f & !0x400
                | register(&mut random) << 5
                | register(&mut random) << 16;
            to.step(&decode(word));
            words.push(word);
        }
        let cond = random.below(14) as u32;
        let goes = holds(CONDITIONS[cond as usize], to.nzcv);
        taken += u32::from(goes);
        to.x[9] = if goes { 2 } else { 1 };
        // To the second MOVZ, or over it.
        words.extend([
            0x5400_0060 | cond,
            MOVZ_X9 | 1 << 5,
            0x1400_0002,
            MOVZ_X9 | 2 << 5,
        ]);
        if run % 4 != 0 {
            words.push(COMPARE);
            to.nzcv = 0b0110;
        } else {
            words.push(0xd503_201f); // nop
        }
        both.check(&words, &from, &to);
    }
    assert!((5000..15000).contains(&taken), "{taken} branches taken");
}
