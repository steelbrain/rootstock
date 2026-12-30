//! The scalar floating-point instructions that compute, compare or convert, each exactly as an ARM CPU
//! does it. The moves and FCSEL always have x86 code.

use core::cmp::Ordering;

use a64::{Cond, Fp1Op, Fp2Op, Fp3Op, Inst, Reg, Round, Size, V};
use state::{Cpu, Flags, Nzcv, to_arm};
use unit::FlagsAt;

use super::float::{BFLOAT16, DOUBLE, Env, Format, HALF, Integer, Rounding, SINGLE};

/// Does `inst` on the registers, but for the PC. False if it is none of this module's: then nothing
/// has changed.
pub(crate) fn operate(cpu: &mut Cpu, inst: &Inst) -> bool {
    Operation {
        env: Env::new(cpu.fpcr),
        cpu,
    }
    .run(inst)
    .is_some()
}

pub(super) const fn format(size: Size) -> Option<Format> {
    match size {
        Size::H => Some(HALF),
        Size::S => Some(SINGLE),
        Size::D => Some(DOUBLE),
        Size::B | Size::Q => None,
    }
}

const fn rounding(round: Round) -> Rounding {
    match round {
        Round::N => Rounding::Even,
        Round::P => Rounding::Up,
        Round::M => Rounding::Down,
        Round::Z => Rounding::Zero,
        Round::A => Rounding::Away,
    }
}

const fn integer(sf: bool, signed: bool) -> Integer {
    let bits = if sf { 64 } else { 32 };
    Integer { signed, bits }
}

const Z: Nzcv = 1 << 30;

/// What a comparison makes of the flags.
const fn compared(order: Option<Ordering>) -> Nzcv {
    match order {
        Some(Ordering::Less) => 0b1000 << 28,
        Some(Ordering::Equal) => 0b0110 << 28,
        Some(Ordering::Greater) => 0b0010 << 28,
        None => 0b0011 << 28,
    }
}

const fn holds(cond: Cond, nzcv: Nzcv) -> bool {
    let n = nzcv >> 31 & 1 != 0;
    let z = nzcv >> 30 & 1 != 0;
    let c = nzcv >> 29 & 1 != 0;
    let v = nzcv >> 28 & 1 != 0;
    match cond {
        Cond::Eq => z,
        Cond::Ne => !z,
        Cond::Cs => c,
        Cond::Cc => !c,
        Cond::Mi => n,
        Cond::Pl => !n,
        Cond::Vs => v,
        Cond::Vc => !v,
        Cond::Hi => c && !z,
        Cond::Ls => !c || z,
        Cond::Ge => n == v,
        Cond::Lt => n != v,
        Cond::Gt => n == v && !z,
        Cond::Le => n != v || z,
        Cond::Al | Cond::Nv => true,
    }
}

struct Operation<'a> {
    cpu: &'a mut Cpu,
    env: Env,
}

impl Operation<'_> {
    /// The number in a vector register.
    fn read(&self, f: Format, register: V) -> u64 {
        self.cpu.v[usize::from(register.0)][0] & f.mask()
    }

    /// The register's other bits become zero, or with FPCR.NEP those of `rest`.
    fn write(&mut self, f: Format, register: V, value: u64, rest: V) {
        let above = if self.env.keeps_the_rest() {
            self.cpu.v[usize::from(rest.0)]
        } else {
            [0; 2]
        };
        self.cpu.v[usize::from(register.0)] = [above[0] & !f.mask() | value, above[1]];
    }

    fn general(&self, register: Reg) -> u64 {
        self.cpu
            .x
            .get(usize::from(register.0))
            .copied()
            .unwrap_or_default()
    }

    /// The zero register has no place.
    fn write_general(&mut self, register: Reg, value: u64) {
        if let Some(to) = self.cpu.x.get_mut(usize::from(register.0)) {
            *to = value;
        }
    }

    fn holds(&self, cond: Cond) -> bool {
        holds(cond, to_arm(FlagsAt::Saved, self.cpu.flags, 0))
    }

    fn compare(&mut self, f: Format, n: u64, m: u64, signal: bool) {
        let order = self.env.compare(f, n, m, signal);
        self.cpu.flags = Flags::from_arm(compared(order));
    }

    fn run(mut self, inst: &Inst) -> Option<()> {
        match *inst {
            Inst::Fp1 { op, size, vd, vn } => {
                let f = format(size)?;
                let n = self.read(f, vn);
                let value = self.one(op, f, n);
                if op == Fp1Op::Mov {
                    // A move is no operation on numbers: it always clears the rest.
                    self.cpu.v[usize::from(vd.0)] = [value, 0];
                } else {
                    self.write(f, vd, value, vd);
                }
            }
            Inst::Fp2 {
                op,
                size,
                vd,
                vn,
                vm,
            } => {
                let f = format(size)?;
                let (n, m) = (self.read(f, vn), self.read(f, vm));
                let value = self.two(op, f, n, m);
                self.write(f, vd, value, vn);
            }
            Inst::Fp3 {
                op,
                size,
                vd,
                vn,
                vm,
                va,
            } => {
                let f = format(size)?;
                let (n, m, a) = (self.read(f, vn), self.read(f, vm), self.read(f, va));
                // Operands are negated before anything looks at them, NaNs too but for FPCR.AH.
                let (less, minus) = match op {
                    Fp3Op::Madd => (false, false),
                    Fp3Op::Msub => (true, false),
                    Fp3Op::Nmadd => (true, true),
                    Fp3Op::Nmsub => (false, true),
                };
                let (n, a) = (self.env.negated(f, n, less), self.env.negated(f, a, minus));
                let value = self.env.mul_add(f, a, n, m);
                self.write(f, vd, value, va);
            }
            Inst::Fcvt { from, to, vd, vn } => {
                let (from, to) = (format(from)?, format(to)?);
                let n = self.read(from, vn);
                let value = self.env.convert(from, to, n);
                self.write(to, vd, value, vd);
            }
            Inst::Bfcvt { vd, vn } => {
                let n = self.read(SINGLE, vn);
                let value = self.env.convert(SINGLE, BFLOAT16, n);
                self.write(BFLOAT16, vd, value, vd);
            }
            Inst::Fcmp {
                signal,
                size,
                vn,
                vm,
            } => {
                let f = format(size)?;
                let (n, m) = (self.read(f, vn), self.read(f, vm));
                self.compare(f, n, m, signal);
            }
            Inst::FcmpZero { signal, size, vn } => {
                let f = format(size)?;
                let n = self.read(f, vn);
                self.compare(f, n, 0, signal);
            }
            Inst::Fccmp {
                signal,
                size,
                vn,
                vm,
                nzcv,
                cond,
            } => {
                let f = format(size)?;
                if self.holds(cond) {
                    let (n, m) = (self.read(f, vn), self.read(f, vm));
                    self.compare(f, n, m, signal);
                } else {
                    self.cpu.flags = Flags::from_arm(Nzcv::from(nzcv) << 28);
                }
            }
            Inst::FpToInt {
                sf,
                signed,
                round,
                size,
                fbits,
                rd,
                vn,
            } => {
                let f = format(size)?;
                let n = self.read(f, vn);
                let (by, to) = (rounding(round), integer(sf, signed));
                let value = self.env.integer_of(f, n, by, to, fbits.into());
                self.write_general(rd, value);
            }
            Inst::IntToFp {
                sf,
                signed,
                size,
                fbits,
                vd,
                rn,
            } => {
                let (f, x) = (format(size)?, self.general(rn));
                let from = integer(sf, signed);
                let value = self.env.float_of(f, x, from, fbits.into());
                self.write(f, vd, value, vd);
            }
            Inst::Fjcvtzs { rd, vn } => {
                let n = self.read(DOUBLE, vn);
                let (value, exact) = self.env.low_integer_of(n);
                self.write_general(rd, value.into());
                self.cpu.flags = Flags::from_arm(if exact { Z } else { 0 });
            }
            _ => return None,
        }
        self.cpu.fpsr |= self.env.raised;
        Some(())
    }

    fn one(&mut self, op: Fp1Op, f: Format, n: u64) -> u64 {
        let env = &mut self.env;
        let current = env.rounding();
        match op {
            Fp1Op::Mov => n,
            Fp1Op::Abs => env.absolute(f, n),
            Fp1Op::Neg => env.negated(f, n, true),
            Fp1Op::Sqrt => env.sqrt(f, n),
            Fp1Op::RintN => env.round(f, n, Rounding::Even, false),
            Fp1Op::RintP => env.round(f, n, Rounding::Up, false),
            Fp1Op::RintM => env.round(f, n, Rounding::Down, false),
            Fp1Op::RintZ => env.round(f, n, Rounding::Zero, false),
            Fp1Op::RintA => env.round(f, n, Rounding::Away, false),
            Fp1Op::RintX => env.round(f, n, current, true),
            Fp1Op::RintI => env.round(f, n, current, false),
            Fp1Op::Rint32Z => env.round_within(f, n, Rounding::Zero, 32),
            Fp1Op::Rint32X => env.round_within(f, n, current, 32),
            Fp1Op::Rint64Z => env.round_within(f, n, Rounding::Zero, 64),
            Fp1Op::Rint64X => env.round_within(f, n, current, 64),
        }
    }

    fn two(&mut self, op: Fp2Op, f: Format, n: u64, m: u64) -> u64 {
        let env = &mut self.env;
        match op {
            Fp2Op::Mul => env.mul(f, n, m),
            Fp2Op::Div => env.div(f, n, m),
            Fp2Op::Add => env.add(f, n, m),
            Fp2Op::Sub => env.sub(f, n, m),
            Fp2Op::Max => env.extreme(f, n, m, true, false),
            Fp2Op::Min => env.extreme(f, n, m, false, false),
            Fp2Op::MaxNm => env.extreme(f, n, m, true, true),
            Fp2Op::MinNm => env.extreme(f, n, m, false, true),
            Fp2Op::Nmul => {
                let product = env.mul(f, n, m);
                env.negated(f, product, true)
            }
        }
    }
}

#[cfg(test)]
mod tests;
