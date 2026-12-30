//! The floating-point instructions of the vector group, lane by lane, each exactly as an ARM CPU does
//! it: the scalar forms, which work on one lane, too.

use a64::{Inst, Lanes, Size, V, V2Op, V3Op, VAcrossOp, VNarrowOp, VPairOp};
use core::cmp::Ordering;
use state::Cpu;

use super::float::{BFLOAT16, Env, HALF, Integer, Rounding, SINGLE, reciprocal, reciprocal_root};
use super::fp::format;

/// Does `inst` on the registers, but for the PC. False if it is none of this module's: then nothing
/// has changed.
pub(super) fn operate(cpu: &mut Cpu, inst: &Inst) -> bool {
    Operation {
        env: Env::new(cpu.fpcr),
        cpu,
    }
    .run(inst)
    .is_some()
}

/// A register's 128 bits, as lanes of some size.
#[derive(Clone, Copy, Debug, Default)]
struct Vector(u128);

impl Vector {
    fn get(self, size: Size, lane: u32) -> u64 {
        let bits = size.bits();
        (self.0 >> (lane * bits)) as u64 & u64::MAX >> (64 - bits)
    }

    fn set(&mut self, size: Size, lane: u32, value: u64) {
        let at = lane * size.bits();
        let mask = u128::from(u64::MAX >> (64 - size.bits())) << at;
        self.0 = self.0 & !mask | u128::from(value) << at & mask;
    }
}

/// How many lanes the vector has.
const fn count(size: Size, lanes: Lanes) -> u32 {
    match lanes {
        Lanes::One => 1,
        Lanes::Low => 64 / size.bits(),
        Lanes::Full => 128 / size.bits(),
    }
}

const fn full(q: bool) -> Lanes {
    if q { Lanes::Full } else { Lanes::Low }
}

const fn half_of(size: Size) -> Size {
    match size {
        Size::Q => Size::D,
        Size::D => Size::S,
        Size::S => Size::H,
        _ => Size::B,
    }
}

const fn twice(size: Size) -> Size {
    match size {
        Size::B => Size::H,
        Size::H => Size::S,
        Size::S => Size::D,
        _ => Size::Q,
    }
}

struct Operation<'a> {
    cpu: &'a mut Cpu,
    env: Env,
}

impl Operation<'_> {
    fn read(&self, register: V) -> Vector {
        let [low, high] = self.cpu.v[usize::from(register.0)];
        Vector(u128::from(high) << 64 | u128::from(low))
    }

    fn write(&mut self, register: V, Vector(value): Vector) {
        self.cpu.v[usize::from(register.0)] = [value as u64, (value >> 64) as u64];
    }

    /// The same, but for one lane with FPCR.NEP above it is what `rest` has.
    fn write_above(&mut self, register: V, size: Size, lanes: Lanes, mut value: Vector, rest: V) {
        if lanes == Lanes::One && self.env.keeps_the_rest() {
            let lowest = value.get(size, 0);
            value = self.read(rest);
            value.set(size, 0, lowest);
        }
        self.write(register, value);
    }

    /// The register = `f` of each lane, and zeros above them.
    fn each(
        &mut self,
        vd: V,
        size: Size,
        lanes: Lanes,
        mut f: impl FnMut(&mut Env, u32) -> u64,
    ) -> Option<()> {
        let mut result = Vector::default();
        for lane in 0..count(size, lanes) {
            result.set(size, lane, f(&mut self.env, lane));
        }
        self.write(vd, result);
        Some(())
    }

    fn run(mut self, inst: &Inst) -> Option<()> {
        match *inst {
            Inst::V3 {
                op,
                esz,
                lanes,
                vd,
                vn,
                vm,
            } => {
                let (n, m) = (self.read(vn), self.read(vm));
                let compares = matches!(
                    op,
                    V3Op::Fcmeq | V3Op::Fcmge | V3Op::Fcmgt | V3Op::Facge | V3Op::Facgt
                );
                let rest = if compares { vm } else { vn };
                self.three(op, esz, lanes, vd, [n, m], rest)?;
            }
            Inst::VElem {
                op,
                esz,
                lanes,
                vd,
                vn,
                vm,
                idx,
            } => {
                let (n, m) = (self.read(vn), self.read(vm));
                let group = match op {
                    V3Op::Fmul | V3Op::Fmulx | V3Op::Fmla | V3Op::Fmls => esz,
                    V3Op::Bfdot => Size::S,
                    V3Op::Fmlal
                    | V3Op::Fmlal2
                    | V3Op::Fmlsl
                    | V3Op::Fmlsl2
                    | V3Op::Bfmlalb
                    | V3Op::Bfmlalt => Size::H,
                    _ => return None,
                };
                let element = m.get(group, idx.into());
                let mut all = Vector::default();
                for lane in 0..count(group, Lanes::Full) {
                    all.set(group, lane, element);
                }
                let rest = if matches!(op, V3Op::Fmla | V3Op::Fmls) {
                    vd
                } else {
                    vn
                };
                self.three(op, esz, lanes, vd, [n, all], rest)?;
            }
            Inst::V2 {
                op,
                esz,
                lanes,
                vd,
                vn,
            } => self.two(op, esz, lanes, vd, vn)?,
            Inst::VNarrow {
                op,
                esz,
                lanes,
                vd,
                vn,
            } => self.narrow(op, esz, lanes, vd, vn)?,
            Inst::Fcvtl { esz, q, vd, vn } => {
                let n = self.read(vn);
                let wide = twice(esz);
                let (from, to) = (format(esz)?, format(wide)?);
                let first = if q { count(wide, Lanes::Full) } else { 0 };
                self.each(vd, wide, Lanes::Full, |env, lane| {
                    env.convert(from, to, n.get(esz, first + lane))
                })?;
            }
            Inst::VFixed {
                to_int,
                signed,
                esz,
                lanes,
                vd,
                vn,
                fbits,
            } => {
                let (f, n) = (format(esz)?, self.read(vn));
                let integer = Integer {
                    signed,
                    bits: esz.bits(),
                };
                let mut result = Vector::default();
                for lane in 0..count(esz, lanes) {
                    let (env, n) = (&mut self.env, n.get(esz, lane));
                    let value = if to_int {
                        env.integer_of(f, n, Rounding::Zero, integer, fbits.into())
                    } else {
                        env.float_of(f, n, integer, fbits.into())
                    };
                    result.set(esz, lane, value);
                }
                self.write_above(vd, esz, lanes, result, vd);
            }
            Inst::VAcross { op, esz, q, vd, vn } => {
                let (max, number) = match op {
                    VAcrossOp::Fmaxv => (true, false),
                    VAcrossOp::Fminv => (false, false),
                    VAcrossOp::Fmaxnmv => (true, true),
                    VAcrossOp::Fminnmv => (false, true),
                    _ => return None,
                };
                let (f, mut n) = (format(esz)?, self.read(vn));
                let mut left = count(esz, full(q));
                // Neighbours first, as the architecture halves the vector until two are left.
                while left > 1 {
                    left /= 2;
                    for lane in 0..left {
                        let (a, b) = (n.get(esz, 2 * lane), n.get(esz, 2 * lane + 1));
                        n.set(esz, lane, self.env.extreme(f, a, b, max, number));
                    }
                }
                let value = n.get(esz, 0);
                self.each(vd, esz, Lanes::One, |_, _| value)?;
            }
            Inst::VPair { op, esz, vd, vn } => {
                let (f, n) = (format(esz)?, self.read(vn));
                let (a, b) = (n.get(esz, 0), n.get(esz, 1));
                let env = &mut self.env;
                let value = match op {
                    VPairOp::Faddp => env.add(f, a, b),
                    VPairOp::Fmaxp => env.extreme(f, a, b, true, false),
                    VPairOp::Fminp => env.extreme(f, a, b, false, false),
                    VPairOp::Fmaxnmp => env.extreme(f, a, b, true, true),
                    VPairOp::Fminnmp => env.extreme(f, a, b, false, true),
                    VPairOp::Addp => return None,
                };
                self.each(vd, esz, Lanes::One, |_, _| value)?;
            }
            Inst::Fcadd {
                rot,
                esz,
                q,
                vd,
                vn,
                vm,
            } => {
                let (n, m) = (self.read(vn), self.read(vm));
                let f = format(esz)?;
                self.each(vd, esz, full(q), |env, lane| {
                    // Plus `m` times i, or times -i.
                    let other = m.get(esz, lane ^ 1);
                    let minus = (lane & 1 == 0) == (rot == 1);
                    let other = env.negated(f, other, minus);
                    env.add(f, n.get(esz, lane), other)
                })?;
            }
            Inst::Fcmla {
                rot,
                esz,
                q,
                vd,
                vn,
                vm,
            } => {
                let m = self.read(vm);
                self.multiply_complex(rot, esz, q, vd, vn, m)?;
            }
            Inst::FcmlaElem {
                rot,
                esz,
                q,
                vd,
                vn,
                vm,
                idx,
            } => {
                let m = self.read(vm);
                let mut all = Vector::default();
                for lane in 0..count(esz, Lanes::Full) {
                    let from = 2 * u32::from(idx) + (lane & 1);
                    all.set(esz, lane, m.get(esz, from));
                }
                self.multiply_complex(rot, esz, q, vd, vn, all)?;
            }
            _ => return None,
        }
        self.cpu.fpsr |= self.env.raised;
        Some(())
    }

    fn multiply_complex(
        &mut self,
        rot: u8,
        esz: Size,
        q: bool,
        vd: V,
        vn: V,
        m: Vector,
    ) -> Option<()> {
        let (f, a, n) = (format(esz)?, self.read(vd), self.read(vn));
        let odd = u32::from(rot & 1);
        self.each(vd, esz, full(q), |env, lane| {
            // One part of `n`, which `odd` tells, times both of `m` or both of `m` times i.
            let part = n.get(esz, lane & !1 | odd);
            let factor = m.get(esz, lane ^ odd);
            let minus = match rot {
                0 => false,
                1 => lane & 1 == 0,
                2 => true,
                _ => lane & 1 == 1,
            };
            let factor = env.negated(f, factor, minus);
            env.mul_add(f, a.get(esz, lane), part, factor)
        })
    }

    fn three(
        &mut self,
        op: V3Op,
        esz: Size,
        lanes: Lanes,
        vd: V,
        [n, m]: [Vector; 2],
        rest: V,
    ) -> Option<()> {
        let sources = [n, m, self.read(vd)];
        let mut result = Vector::default();
        for lane in 0..count(esz, lanes) {
            let value = self.lane_of_three(op, esz, lanes, lane, sources)?;
            result.set(esz, lane, value);
        }
        self.write_above(vd, esz, lanes, result, rest);
        Some(())
    }

    fn lane_of_three(
        &mut self,
        op: V3Op,
        esz: Size,
        lanes: Lanes,
        lane: u32,
        [first, second, old]: [Vector; 3],
    ) -> Option<u64> {
        let f = format(esz)?;
        let env = &mut self.env;
        let [n, m, d] = [first, second, old].map(|v| v.get(esz, lane));
        let all = |holds: bool| if holds { f.mask() } else { 0 };
        let extreme = |env: &mut Env, [n, m]: [u64; 2], max| env.extreme(f, n, m, max, false);
        let number = |env: &mut Env, [n, m]: [u64; 2], max| env.extreme(f, n, m, max, true);
        // Two neighbours of the first vector, and behind those of the second.
        let pair = {
            let half = (count(esz, lanes) / 2).max(1);
            let from = if lane < half { first } else { second };
            [0, 1].map(|next| from.get(esz, 2 * (lane % half) + next))
        };
        // The lanes of half the size: the lower one of this lane, or of all lanes the lower ones.
        let narrow = half_of(esz);
        let inside = |odd: u32| [first, second].map(|v| v.get(narrow, 2 * lane + odd));
        let upper = count(esz, lanes);
        let long = |from: u32| [first, second].map(|v| v.get(narrow, from + lane));
        Some(match op {
            V3Op::Fadd => env.add(f, n, m),
            V3Op::Fsub => env.sub(f, n, m),
            V3Op::Fmul => env.mul(f, n, m),
            V3Op::Fdiv => env.div(f, n, m),
            V3Op::Fmulx => env.mul_extended(f, n, m),
            V3Op::Fabd => {
                let difference = env.sub(f, n, m);
                env.absolute(f, difference)
            }
            V3Op::Fmla => env.mul_add(f, d, n, m),
            V3Op::Fmls => {
                let n = env.negated(f, n, true);
                env.mul_add(f, d, n, m)
            }
            V3Op::Frecps => env.reciprocal_step(f, n, m),
            V3Op::Frsqrts => env.root_step(f, n, m),
            V3Op::Fmax => extreme(env, [n, m], true),
            V3Op::Fmin => extreme(env, [n, m], false),
            V3Op::Fmaxnm => number(env, [n, m], true),
            V3Op::Fminnm => number(env, [n, m], false),
            V3Op::Fcmeq => all(env.compare(f, n, m, false) == Some(Ordering::Equal)),
            V3Op::Fcmge => all(env.compare(f, n, m, true).is_some_and(Ordering::is_ge)),
            V3Op::Fcmgt => all(env.compare(f, n, m, true).is_some_and(Ordering::is_gt)),
            V3Op::Facge => {
                let (n, m) = (env.absolute(f, n), env.absolute(f, m));
                let order = env.compare(f, n, m, true);
                all(order.is_some_and(Ordering::is_ge))
            }
            V3Op::Facgt => {
                let (n, m) = (env.absolute(f, n), env.absolute(f, m));
                let order = env.compare(f, n, m, true);
                all(order.is_some_and(Ordering::is_gt))
            }
            V3Op::Faddp => env.add(f, pair[0], pair[1]),
            V3Op::Fmaxp => extreme(env, pair, true),
            V3Op::Fminp => extreme(env, pair, false),
            V3Op::Fmaxnmp => number(env, pair, true),
            V3Op::Fminnmp => number(env, pair, false),
            V3Op::Fmlal | V3Op::Fmlal2 | V3Op::Fmlsl | V3Op::Fmlsl2 => {
                let high = matches!(op, V3Op::Fmlal2 | V3Op::Fmlsl2);
                let [n, m] = long(if high { upper } else { 0 });
                let minus = matches!(op, V3Op::Fmlsl | V3Op::Fmlsl2);
                let n = env.negated(HALF, n, minus);
                env.mul_add_long(d, n, m)
            }
            V3Op::Bfmlalb => env.brain_mul_add(d, inside(0)),
            V3Op::Bfmlalt => env.brain_mul_add(d, inside(1)),
            V3Op::Bfdot => env.brain_dot(d, [inside(0), inside(1)]),
            V3Op::Bfmmla => {
                // Rows of four, of `n` by the lane's upper half and of `m` by its place in that.
                let (row, column) = (lane / 2 * 4, lane % 2 * 4);
                let pair = |k| [first.get(Size::H, row + k), second.get(Size::H, column + k)];
                let sum = env.brain_dot(d, [pair(0), pair(1)]);
                env.brain_dot(sum, [pair(2), pair(3)])
            }
            _ => return None,
        })
    }

    fn two(&mut self, op: V2Op, esz: Size, lanes: Lanes, vd: V, vn: V) -> Option<()> {
        let n = self.read(vn);
        let mut result = Vector::default();
        for lane in 0..count(esz, lanes) {
            let value = lane_of_two(&mut self.env, op, esz, n.get(esz, lane))?;
            result.set(esz, lane, value);
        }
        let compares = matches!(
            op,
            V2Op::Fcmeq | V2Op::Fcmgt | V2Op::Fcmge | V2Op::Fcmle | V2Op::Fcmlt
        );
        if compares {
            // With zero, which has no register to keep anything of.
            self.write(vd, result);
        } else {
            self.write_above(vd, esz, lanes, result, vd);
        }
        Some(())
    }

    fn narrow(&mut self, op: VNarrowOp, esz: Size, lanes: Lanes, vd: V, vn: V) -> Option<()> {
        let n = self.read(vn);
        let wide = twice(esz);
        let (from, to) = (format(wide)?, format(esz)?);
        let high = lanes == Lanes::Full;
        let mut result = if high {
            self.read(vd)
        } else {
            Vector::default()
        };
        let (count, first) = match lanes {
            Lanes::One => (1, 0),
            Lanes::Low => (count(wide, Lanes::Full), 0),
            Lanes::Full => (count(wide, Lanes::Full), count(wide, Lanes::Full)),
        };
        if high {
            result.0 &= u128::from(u64::MAX);
        }
        for lane in 0..count {
            let n = n.get(wide, lane);
            let value = match op {
                VNarrowOp::Fcvtn => self.env.convert(from, to, n),
                VNarrowOp::Fcvtxn => self.env.convert_by(from, to, n, Rounding::Odd),
                VNarrowOp::Bfcvtn => self.env.convert(SINGLE, BFLOAT16, n),
                _ => return None,
            };
            result.set(esz, first + lane, value);
        }
        self.write_above(vd, esz, lanes, result, vd);
        Some(())
    }
}

fn lane_of_two(env: &mut Env, op: V2Op, esz: Size, n: u64) -> Option<u64> {
    match op {
        V2Op::Urecpe => return Some(estimate_reciprocal(n)),
        V2Op::Ursqrte => return Some(estimate_root(n)),
        _ => {}
    }
    let f = format(esz)?;
    let current = env.rounding();
    let all = |holds: bool| if holds { f.mask() } else { 0 };
    let to = |signed| Integer {
        signed,
        bits: esz.bits(),
    };
    let mut integer = |by, signed| env.integer_of(f, n, by, to(signed), 0);
    Some(match op {
        V2Op::Fcvtns => integer(Rounding::Even, true),
        V2Op::Fcvtnu => integer(Rounding::Even, false),
        V2Op::Fcvtms => integer(Rounding::Down, true),
        V2Op::Fcvtmu => integer(Rounding::Down, false),
        V2Op::Fcvtps => integer(Rounding::Up, true),
        V2Op::Fcvtpu => integer(Rounding::Up, false),
        V2Op::Fcvtzs => integer(Rounding::Zero, true),
        V2Op::Fcvtzu => integer(Rounding::Zero, false),
        V2Op::Fcvtas => integer(Rounding::Away, true),
        V2Op::Fcvtau => integer(Rounding::Away, false),
        V2Op::Scvtf => env.float_of(f, n, to(true), 0),
        V2Op::Ucvtf => env.float_of(f, n, to(false), 0),
        V2Op::Fabs => env.absolute(f, n),
        V2Op::Fneg => env.negated(f, n, true),
        V2Op::Fsqrt => env.sqrt(f, n),
        V2Op::Fcmeq => all(env.compare(f, n, 0, false) == Some(Ordering::Equal)),
        V2Op::Fcmgt => all(env.compare(f, n, 0, true).is_some_and(Ordering::is_gt)),
        V2Op::Fcmge => all(env.compare(f, n, 0, true).is_some_and(Ordering::is_ge)),
        V2Op::Fcmle => all(env.compare(f, n, 0, true).is_some_and(Ordering::is_le)),
        V2Op::Fcmlt => all(env.compare(f, n, 0, true).is_some_and(Ordering::is_lt)),
        V2Op::Frintn => env.round(f, n, Rounding::Even, false),
        V2Op::Frintm => env.round(f, n, Rounding::Down, false),
        V2Op::Frintp => env.round(f, n, Rounding::Up, false),
        V2Op::Frintz => env.round(f, n, Rounding::Zero, false),
        V2Op::Frinta => env.round(f, n, Rounding::Away, false),
        V2Op::Frintx => env.round(f, n, current, true),
        V2Op::Frinti => env.round(f, n, current, false),
        V2Op::Frint32z => env.round_within(f, n, Rounding::Zero, 32),
        V2Op::Frint32x => env.round_within(f, n, current, 32),
        V2Op::Frint64z => env.round_within(f, n, Rounding::Zero, 64),
        V2Op::Frint64x => env.round_within(f, n, current, 64),
        V2Op::Frecpe => env.estimate_reciprocal(f, n),
        V2Op::Frsqrte => env.estimate_root(f, n),
        V2Op::Frecpx => env.reciprocal_exponent(f, n),
        _ => return None,
    })
}

/// URECPE.
fn estimate_reciprocal(n: u64) -> u64 {
    if n >> 31 == 0 {
        0xffff_ffff
    } else {
        reciprocal((n >> 23) as u32) << 23
    }
}

/// URSQRTE.
fn estimate_root(n: u64) -> u64 {
    if n >> 30 == 0 {
        0xffff_ffff
    } else {
        reciprocal_root((n >> 23) as u32) << 23
    }
}

#[cfg(test)]
mod tests;
