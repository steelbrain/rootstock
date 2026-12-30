//! PF and AF, as Apple's CPUs have them for Intel programs, against the rules that were measured on one: see docs/interfaces.md, section 9.
#![cfg(target_arch = "x86_64")]

use a64::{Cond, FlagOp, HintOp, Inst, LogicOp, Reg, Shift, Size, SysReg, decode};
use a64_tests::random::Random;
use a64_tests::{
    CODE_AT, Disturbance, Disturbed, Machine, Outcome, State, WINDOW_AT, WINDOW_BYTES, Window,
};
use by_hand::Translator;
use run_user::{Error, Tester};
use state::{Features, Plan};

const N: u32 = 1 << 31;
const Z: u32 = 1 << 30;
const C: u32 = 1 << 29;
const V: u32 = 1 << 28;
const AF: u32 = 1 << 27;
const PF: u32 = 1 << 26;
const INTELS: u32 = PF | AF;

/// `mrs x2, nzcv`
const MRS: u32 = 0xd53b_4202;

fn tester() -> Result<Tester<Translator>, Error> {
    let plan = Plan::new(Features::default());
    let tester = Tester::new(Translator::new(plan.clone()), plan)?;
    Ok(tester.with_intels_flags())
}

const START: State = State {
    x: [0; 31],
    sp: 0,
    pc: CODE_AT,
    nzcv: 0,
    v: [0; 32],
    fpcr: 0,
    fpsr: 0,
};

const fn flag(holds: bool, flag: u32) -> u32 {
    if holds { flag } else { 0 }
}

fn cut(sf: bool, value: u64) -> u64 {
    if sf { value } else { value & 0xffff_ffff }
}

fn is_negative(sf: bool, value: u64) -> bool {
    value >> (if sf { 63 } else { 31 }) & 1 != 0
}

fn parity(result: u64) -> u32 {
    flag((result as u8).count_ones().is_multiple_of(2), PF)
}

/// `n + m + carry`, or with `sub` `n - m` and 1 less without a carry.
fn sum(sf: bool, sub: bool, n: u64, m: u64, carry: bool) -> (u64, u32) {
    let (n, m) = (cut(sf, n), cut(sf, m));
    let added = if sub { cut(sf, !m) } else { m };
    let whole = u128::from(n) + u128::from(added) + u128::from(carry);
    let result = cut(sf, whole as u64);
    let overflows = is_negative(sf, (n ^ result) & (added ^ result));
    let flags = flag(is_negative(sf, result), N)
        | flag(result == 0, Z)
        | flag(whole != u128::from(result), C)
        | flag(overflows, V)
        | parity(result)
        // Intel's is a borrow after a subtraction, so it goes by the operand as it was.
        | flag((n ^ m ^ result) & 16 != 0, AF);
    (result, flags)
}

fn holds(cond: Cond, nzcv: u32) -> bool {
    state::holds(cond as u8, nzcv)
}

#[derive(Clone, Copy)]
struct Model {
    x: [u64; 31],
    nzcv: u32,
    d: [f64; 2],
}

impl Model {
    fn get(&self, register: Reg) -> u64 {
        self.x.get(usize::from(register.0)).copied().unwrap_or(0)
    }

    fn set(&mut self, register: Reg, value: u64) {
        if let Some(x) = self.x.get_mut(usize::from(register.0)) {
            *x = value;
        }
    }

    fn add(&mut self, sf: bool, sub: bool, s: bool, rd: Reg, [n, m]: [u64; 2], carry: bool) {
        let (result, flags) = sum(sf, sub, n, m, carry);
        self.set(rd, result);
        if s {
            self.nzcv = flags;
        }
    }

    fn compare(&mut self) {
        self.nzcv = match self.d[0].partial_cmp(&self.d[1]) {
            None => C | V,
            Some(std::cmp::Ordering::Less) => N,
            Some(std::cmp::Ordering::Equal) => Z | C,
            Some(std::cmp::Ordering::Greater) => C,
        };
    }

    /// Gives how many instructions it goes on by. `None`: the model has no such instruction.
    fn step(&mut self, inst: &Inst) -> Option<usize> {
        let before = self.nzcv;
        let has = |flag: u32| before & flag != 0;
        match *inst {
            Inst::Hint {
                op: HintOp::Nop, ..
            } => {}
            Inst::AddSubImm {
                sf,
                sub,
                s,
                rd,
                rn,
                imm,
            } => self.add(sf, sub, s, rd, [self.get(rn), imm.into()], sub),
            Inst::AddSubReg {
                sf,
                sub,
                s,
                rd,
                rn,
                rm,
                shift: Shift::Lsl,
                amount,
            } => {
                let m = self.get(rm) << amount;
                self.add(sf, sub, s, rd, [self.get(rn), m], sub);
            }
            Inst::AddSubCarry {
                sf,
                sub,
                s,
                rd,
                rn,
                rm,
            } => self.add(sf, sub, s, rd, [self.get(rn), self.get(rm)], has(C)),
            Inst::LogicImm {
                sf,
                op: LogicOp::Ands,
                rd,
                rn,
                imm,
            } => self.and(sf, rd, self.get(rn) & imm),
            Inst::LogicReg {
                sf,
                op: LogicOp::Ands,
                invert,
                rd,
                rn,
                rm,
                shift: Shift::Lsl,
                amount,
            } => {
                let m = self.get(rm) << amount;
                self.and(sf, rd, self.get(rn) & if invert { !m } else { m });
            }
            Inst::CondCmpReg {
                sf,
                sub,
                rn,
                rm,
                nzcv,
                cond,
            } => self.compare_if(sf, sub, [self.get(rn), self.get(rm)], nzcv, cond),
            Inst::CondCmpImm {
                sf,
                sub,
                rn,
                imm,
                nzcv,
                cond,
            } => self.compare_if(sf, sub, [self.get(rn), imm.into()], nzcv, cond),
            Inst::Rmif { rn, rotate, mask } => {
                let new = (self.get(rn).rotate_right(rotate.into()) as u32) << 28;
                let mask = u32::from(mask) << 28;
                self.nzcv = before & !mask | new & mask;
            }
            Inst::Setf { size, rn } => {
                let (value, sign) = (self.get(rn), size.bits() - 1);
                let [top, above] = [sign, sign + 1].map(|bit| value >> bit & 1 != 0);
                let zero = value << (64 - size.bits()) == 0;
                self.nzcv =
                    before & (C | INTELS) | flag(top, N) | flag(zero, Z) | flag(top != above, V);
            }
            Inst::Flag { op: FlagOp::Cfinv } => self.nzcv ^= C,
            Inst::Flag { op: FlagOp::Axflag } => {
                self.nzcv = flag(has(Z) || has(V), Z) | flag(has(C) && !has(V), C);
            }
            Inst::Flag { op: FlagOp::Xaflag } => {
                let (z, c) = (has(Z), has(C));
                self.nzcv =
                    flag(!c && !z, N) | flag(z && c, Z) | flag(c || z, C) | flag(!c && z, V);
            }
            Inst::Fcmp { size: Size::D, .. } => self.compare(),
            // Nobody has published what one does whose condition doesn't hold. Here it clears both.
            Inst::Fccmp {
                size: Size::D,
                nzcv,
                cond,
                ..
            } => {
                if holds(cond, before) {
                    self.compare();
                } else {
                    self.nzcv = u32::from(nzcv) << 28;
                }
            }
            Inst::Mrs {
                reg: SysReg::NZCV,
                rt,
            } => self.set(rt, before.into()),
            Inst::Msr {
                reg: SysReg::NZCV,
                rt,
            } => self.nzcv = self.get(rt) as u32 & (0xf << 28 | INTELS),
            Inst::BCond { cond, off, .. } => {
                return Some(if holds(cond, before) {
                    off as usize / 4
                } else {
                    1
                });
            }
            _ => return None,
        }
        Some(1)
    }

    fn and(&mut self, sf: bool, rd: Reg, result: u64) {
        let result = cut(sf, result);
        self.set(rd, result);
        self.nzcv = flag(is_negative(sf, result), N) | flag(result == 0, Z) | parity(result);
    }

    fn compare_if(&mut self, sf: bool, sub: bool, operands: [u64; 2], nzcv: u8, cond: Cond) {
        if holds(cond, self.nzcv) {
            self.add(sf, sub, true, Reg::ZR, operands, sub);
        } else {
            self.nzcv = self.nzcv & INTELS | u32::from(nzcv) << 28;
        }
    }

    fn run(&mut self, words: &[u32]) -> Option<()> {
        let mut at = 0;
        while at < words.len() {
            at += self.step(&decode(words[at]))?;
        }
        Some(())
    }
}

/// x2 and the flags that the words leave.
fn flags_after(tester: &mut Tester<Translator>, words: &[u32], state: &State) -> (u64, u32) {
    let mut state = *state;
    let mut window = Window {
        at: WINDOW_AT,
        bytes: &mut Box::new([0; WINDOW_BYTES]),
    };
    let outcome = tester.run(words, &mut state, &mut window);
    assert_eq!(outcome, Outcome::Done, "{words:08x?}");
    (state.x[2], state.nzcv)
}

/// All pairs of lowest bytes, with something above them that has its own carries, in each instruction that makes them of two registers.
#[test]
fn arithmetic_sets_the_flags_as_intel_does() {
    // x5 = x0 op x1.
    const OPS: [u32; 8] = [
        0x2b01_0005, // adds
        0x6b01_0005, // subs
        0x3a01_0005, // adcs
        0x7a01_0005, // sbcs
        0x6a01_0005, // ands
        0x6a21_0005, // bics
        0x3a41_e000, // ccmn, al
        0x7a41_e000, // ccmp, al
    ];
    let mut tester = tester().unwrap();
    let mut random = Random(0x1f);
    let mut seen = [0u32; 4];
    for op in OPS {
        for sf in [0, 1 << 31] {
            // As this is translated once and entered many times.
            let words = [op | sf, MRS];
            for pair in 0..1u32 << 16 {
                let above = random.word() & !0xff;
                let mut state = START;
                state.x[0] = u64::from(pair & 0xff | above) << 32 | u64::from(pair & 0xff | above);
                state.x[1] = u64::from(pair >> 8) | u64::from(random.word() & !0xff);
                state.nzcv = random.word() & (0xf << 28 | INTELS);
                let mut model = Model {
                    x: state.x,
                    nzcv: state.nzcv,
                    d: [0.0; 2],
                };
                model.run(&words).unwrap();
                let (x2, nzcv) = flags_after(&mut tester, &words, &state);
                assert_eq!(
                    (x2 as u32, nzcv),
                    (model.nzcv, model.nzcv),
                    "{op:#x} of {:#x} and {:#x} from {:#x}",
                    state.x[0],
                    state.x[1],
                    state.nzcv
                );
                seen[(nzcv >> 26 & 3) as usize] += 1;
            }
        }
    }
    assert!(seen.iter().all(|&times| times > 1000), "{seen:?}");
}

/// One of the instructions that the model has.
fn word(random: &mut Random) -> u32 {
    // x5 and x17 have no home in the plan. 31 is no register but where it can only be ZR.
    let register = |random: &mut Random| [0, 1, 19, 20, 5, 17][random.below(6) as usize];
    let or_none = |random: &mut Random, register: u32| {
        if random.below(4) == 0 { 31 } else { register }
    };
    let (rd, rn, rm) = (register(random), register(random), register(random));
    let (rd, zn) = (or_none(random, rd), or_none(random, rn));
    let sf = random.word() & 1 << 31;
    let sub = random.word() & 1 << 30;
    let cond = random.word() & 0xf << 12;
    let of_three = rm << 16 | rn << 5 | rd;
    match random.below(20) {
        0..=2 => 0x3100_0000 | sf | sub | random.word() & 0x40_fc00 | rn << 5 | rd,
        3 => 0x3100_0000 | sf | sub | rn << 5 | rd,
        4..=5 => 0x2b00_0000 | sf | sub | (random.below(4) as u32 * 3) << 10 | of_three,
        6..=7 => 0x3a00_0000 | sf | sub | of_three,
        8 => 0x7200_0000 | sf | random.word() & 0x7f_fc00 | rn << 5 | rd,
        9 => 0x6a00_0000 | sf | random.word() & 1 << 21 | of_three,
        10 => 0x3a40_0000 | sf | sub | cond | rm << 16 | zn << 5 | random.word() & 15,
        11 => 0x3a40_0800 | sf | sub | cond | random.word() & 0x1f_000f | zn << 5,
        12 => 0xba00_0400 | random.word() & 0x1f_800f | zn << 5,
        13 => 0xd500_401f | (random.below(3) as u32) << 5,
        14 => 0x3a00_080d | random.word() & 1 << 14 | zn << 5,
        15 => 0xd53b_4200 | rd,
        16 => 0xd51b_4200 | rd,
        17 if random.below(2) == 0 => 0x1e61_2000,
        17 => 0x1e61_0400 | cond | random.word() & 15,
        // Over one or two instructions.
        18 => 0x5400_0000 | (2 + random.below(2) as u32) << 5 | random.below(14) as u32,
        // sub and adc, which set none.
        _ => (if sub == 0 { 0x4b00_0000 } else { 0x1a00_0000 }) | sf | of_three,
    }
}

/// With the ways that flags have from one instruction to the next, and a run that is interrupted anywhere in them.
#[test]
fn the_flags_reach_whoever_reads_them() {
    let mut tester = tester().unwrap();
    let mut random = Random(0x2e);
    let numbers = [1.0, 2.0, f64::NAN];
    let (mut runs, mut interrupted) = (0, 0);
    while runs < 6000 {
        let length = 1 + random.below(9) as usize;
        let mut words = Vec::new();
        while words.len() < length {
            let word = word(&mut random);
            words.push(word);
            // CCMP and the branch behind it are done together.
            if word & 0x3fe0_0410 == 0x3a40_0000 && random.below(2) == 0 {
                words.push(0x5400_0040 | random.below(14) as u32);
            }
        }
        // Two that no jump leads past.
        words.extend([MRS, 0xd503_201f]);
        for _ in 0..3 {
            let mut state = START;
            for x in &mut state.x {
                *x = if random.below(3) == 0 {
                    [0, 1, 15, 16, 0xff, 1 << 31, 1 << 63, u64::MAX][random.below(8) as usize]
                } else {
                    u64::from(random.word()) << 32 | u64::from(random.word())
                };
            }
            state.nzcv = random.word() & (0xf << 28 | INTELS);
            let d = [0; 2].map(|_: i32| numbers[random.below(3) as usize]);
            (state.v[0], state.v[1]) = (d[0].to_bits().into(), d[1].to_bits().into());
            let mut model = Model {
                x: state.x,
                nzcv: state.nzcv,
                d,
            };
            if model.run(&words).is_none() {
                break;
            }
            runs += 1;
            let by = match random.below(4) {
                0 => None,
                1 => Some(Disturbance::Interrupt(random.below(60) as u32)),
                _ => Some(Disturbance::Interrupts(random.below(60) as u32)),
            };
            let mut after = state;
            let mut memory = Box::new([0; WINDOW_BYTES]);
            let mut window = Window {
                at: WINDOW_AT,
                bytes: &mut memory,
            };
            let outcome = match by {
                None => tester.run(&words, &mut after, &mut window),
                Some(by) => {
                    let mut seen = |_: &mut State, _: &[u8; WINDOW_BYTES]| interrupted += 1;
                    tester.run_disturbed(&words, &mut after, &mut window, by, &mut seen)
                }
            };
            assert_eq!(outcome, Outcome::Done);
            let told = |state: &State| {
                words.iter().fold(String::new(), |told, &word| {
                    format!("{told}\n{word:#010x} {}", decode(word))
                }) + &format!("\n{by:?} from {state:x?}")
            };
            assert_eq!(after.nzcv, model.nzcv, "{}", told(&state));
            assert_eq!(after.x, model.x, "{}", told(&state));
        }
    }
    assert!(interrupted > 10_000, "{interrupted}");
}
