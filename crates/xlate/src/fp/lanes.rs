//! Floating point on vectors, and the scalar forms of the vector group.
//!
//! What the module above says of one number holds of each lane: x86 traps if any lane needs it, and the
//! runtime then does them all. A vector of 64 bits is 128 with zeros above, so that nothing there traps
//! or tells of anything; where zeros would, the lower half is there twice.

use a64::{Inst, Lanes, Reg, Round, Size, V, V2Op, V3Op, VAcrossOp, VNarrowOp, VPairOp};
use unit::Ctx;

use super::nans::{Factor, PASSES};
use super::{AS_MXCSR, DOWN, QUIET, TO_EVEN, TO_ZERO, UP, power, width};
use crate::asm::{Alu, Cc, Mem, RAX, RCX, RDX, Rm, Shift, Vm, Vop, Width, Xmm};
use crate::emit::{Done, Emitter, Uncovered};
use crate::vector::{SRLD, SRLDQ, SRLQ, Spread, number_bits, sign, splat};
use crate::vop::*;

/// The predicates of `VCMPPS`. Of these only the first and the last two let a quiet NaN pass.
pub(super) const EQUAL: u8 = 0;
const LESS: u8 = 1;
const LESS_OR_EQUAL: u8 = 2;
pub(super) const GREATER_OR_EQUAL: u8 = 13;
const GREATER: u8 = 14;
pub(super) const UNORDERED: u8 = 3;
pub(super) const NOT_LESS: u8 = 5;
pub(super) const ORDERED: u8 = 7;
const EQUAL_OR_UNORDERED: u8 = 8;
const LESS_QUIET: u8 = 0x11;

/// An operation on S and on D: of one lane, and of all.
#[derive(Clone, Copy)]
pub(super) struct Float {
    pub(super) one: [Vop; 2],
    pub(super) all: [Vop; 2],
}

macro_rules! float {
    ($($name:ident = $ss:ident $sd:ident $ps:ident $pd:ident,)*) => {
        $(pub(super) const $name: Float = Float { one: [$ss, $sd], all: [$ps, $pd] };)*
    };
}

float! {
    ADD = VADDSS VADDSD VADDPS VADDPD,
    SUB = VSUBSS VSUBSD VSUBPS VSUBPD,
    MUL = VMULSS VMULSD VMULPS VMULPD,
    DIV = VDIVSS VDIVSD VDIVPS VDIVPD,
    MAX = VMAXSS VMAXSD VMAXPS VMAXPD,
    MIN = VMINSS VMINSD VMINPS VMINPD,
    SQRT = VSQRTSS VSQRTSD VSQRTPS VSQRTPD,
    CMP = VCMPSS VCMPSD VCMPPS VCMPPD,
    ROUND = VROUNDSS VROUNDSD VROUNDPS VROUNDPD,
    MADD = VFMADD231SS VFMADD231SD VFMADD231PS VFMADD231PD,
    NMADD = VFNMADD231SS VFNMADD231SD VFNMADD231PS VFNMADD231PD,
    MSUB = VFMSUB231SS VFMSUB231SD VFMSUB231PS VFMSUB231PD,
    NMSUB = VFNMSUB231SS VFNMSUB231SD VFNMSUB231PS VFNMSUB231PD,
}

/// Which lanes an instruction works on.
#[derive(Clone, Copy)]
pub(super) struct Shape {
    pub(super) lanes: Lanes,
    pub(super) esz: Size,
}

impl Shape {
    pub(super) const fn one(esz: Size) -> Shape {
        Shape {
            lanes: Lanes::One,
            esz,
        }
    }

    pub(super) fn of(self, float: Float) -> Vop {
        let ops = if self.lanes == Lanes::One {
            float.one
        } else {
            float.all
        };
        ops[usize::from(self.esz == Size::D)]
    }

    pub(super) fn packed(self, single: Vop, double: Vop) -> Vop {
        if self.esz == Size::D { double } else { single }
    }
}

const fn full(q: bool) -> Lanes {
    if q { Lanes::Full } else { Lanes::Low }
}

/// Which numbers a comparison finds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    Equal,
    GreaterOrEqual,
    Greater,
    LessOrEqual,
    Less,
}

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn vector_float(&mut self, inst: &Inst) -> Done {
        match *inst {
            Inst::V3 {
                op,
                esz: esz @ (Size::S | Size::D),
                lanes,
                vd,
                vn,
                vm,
            } => {
                let shape = Shape { lanes, esz };
                match op {
                    V3Op::Fadd => self.each(ADD, shape, vd, vn, vm),
                    V3Op::Fsub => self.each(SUB, shape, vd, vn, vm),
                    // Zero times infinity is invalid for x86, and then the runtime makes it 2.
                    V3Op::Fmul | V3Op::Fmulx => self.each(MUL, shape, vd, vn, vm),
                    V3Op::Fdiv => self.each(DIV, shape, vd, vn, vm),
                    V3Op::Fabd => self.difference(shape, vd, vn, vm),
                    V3Op::Fmax | V3Op::Fmaxnm => {
                        self.extremes(true, op == V3Op::Fmaxnm, shape, vd, [vn, vm]);
                    }
                    V3Op::Fmin | V3Op::Fminnm => {
                        self.extremes(false, op == V3Op::Fminnm, shape, vd, [vn, vm]);
                    }
                    V3Op::Fmla | V3Op::Fmls => {
                        let [_, u, _] = self.vector_scratch();
                        let factor = Factor {
                            from: vm,
                            lane: None,
                        };
                        if self.is_again() {
                            let minus = op == V3Op::Fmls;
                            let op = if minus { NMADD } else { MADD };
                            self.sum_and_nans(op, [false, minus], shape, vd, [vd, vn], factor);
                            return Ok(());
                        }
                        let m = self.source(vm, shape, u);
                        let from = (m, vm, number_bits(lanes, esz));
                        self.accumulate_lanes(op == V3Op::Fmls, shape, vd, vn, from);
                    }
                    V3Op::Fcmeq => self.compare_floats(Order::Equal, false, shape, vd, vn, vm),
                    V3Op::Fcmge => {
                        self.compare_floats(Order::GreaterOrEqual, false, shape, vd, vn, vm);
                    }
                    V3Op::Fcmgt => self.compare_floats(Order::Greater, false, shape, vd, vn, vm),
                    V3Op::Facge => {
                        self.compare_floats(Order::GreaterOrEqual, true, shape, vd, vn, vm);
                    }
                    V3Op::Facgt => self.compare_floats(Order::Greater, true, shape, vd, vn, vm),
                    V3Op::Frecps => self.reciprocal_step(shape, vd, vn, vm),
                    V3Op::Frsqrts => self.root_step(shape, vd, vn, vm),
                    V3Op::Faddp => self.pairs(op, shape, vd, vn, vm),
                    V3Op::Fmaxp | V3Op::Fmaxnmp | V3Op::Fminp | V3Op::Fminnmp => {
                        self.pairs(op, shape, vd, vn, vm);
                    }
                    V3Op::Bfdot | V3Op::Bfmmla | V3Op::Bfmlalb | V3Op::Bfmlalt => {
                        return self.brain_float(inst);
                    }
                    _ => return self.rare_float(inst),
                }
            }
            Inst::VElem {
                op: V3Op::Bfdot | V3Op::Bfmlalb | V3Op::Bfmlalt,
                ..
            } => return self.brain_float(inst),
            Inst::VElem {
                op: op @ (V3Op::Fmul | V3Op::Fmulx | V3Op::Fmla | V3Op::Fmls),
                esz: esz @ (Size::S | Size::D),
                lanes,
                vd,
                vn,
                vm,
                idx,
            } => {
                let shape = Shape { lanes, esz };
                let [t, ..] = self.vector_scratch();
                let is_sum = matches!(op, V3Op::Fmla | V3Op::Fmls);
                if is_sum && self.is_again() {
                    let minus = op == V3Op::Fmls;
                    let op = if minus { NMADD } else { MADD };
                    let factor = Factor {
                        from: vm,
                        lane: Some(idx),
                    };
                    self.sum_and_nans(op, [false, minus], shape, vd, [vd, vn], factor);
                    return Ok(());
                }
                let m = self.element(shape, vm, idx);
                if is_sum {
                    let lane = number_bits(Lanes::One, esz) << idx;
                    self.accumulate_lanes(op == V3Op::Fmls, shape, vd, vn, (m, vm, lane));
                } else {
                    let clean = self.is_clear(vn, shape);
                    let n = self.source(vn, shape, t);
                    let known = self.vector_has_numbers(vn, number_bits(lanes, esz))
                        && self.vector_has_numbers(vm, number_bits(Lanes::One, esz) << idx)
                        && !self.has_met(self.word());
                    self.calculate(MUL, shape, vd, n, m.into(), clean);
                    self.numbers_from(known, shape, vd);
                }
            }
            Inst::V2 {
                op,
                esz: esz @ (Size::S | Size::D),
                lanes,
                vd,
                vn,
            } => self.one_vector(op, Shape { lanes, esz }, vd, vn)?,
            Inst::VAcross {
                op,
                esz: Size::S,
                vd,
                vn,
                ..
            } => {
                let largest = match op {
                    VAcrossOp::Fmaxv | VAcrossOp::Fmaxnmv => true,
                    VAcrossOp::Fminv | VAcrossOp::Fminnmv => false,
                    _ => return Err(Uncovered),
                };
                self.extreme_across(largest, vd, vn);
            }
            Inst::VPair {
                op,
                esz: esz @ (Size::S | Size::D),
                vd,
                vn,
            } => self.pair_to_one(op, esz, vd, vn)?,
            Inst::Fcadd {
                rot,
                esz: esz @ (Size::S | Size::D),
                q,
                vd,
                vn,
                vm,
            } => self.add_turned(
                rot,
                Shape {
                    lanes: full(q),
                    esz,
                },
                vd,
                vn,
                vm,
            ),
            Inst::Fcmla {
                rot,
                esz: esz @ (Size::S | Size::D),
                q,
                vd,
                vn,
                vm,
            } => {
                let shape = Shape {
                    lanes: full(q),
                    esz,
                };
                let [_, u, _] = self.vector_scratch();
                let m = self.source(vm, shape, u);
                self.accumulate_complex(rot, shape, vd, vn, m);
            }
            Inst::FcmlaElem {
                rot,
                esz: Size::S,
                q,
                vd,
                vn,
                vm,
                idx,
            } => {
                let shape = Shape {
                    lanes: full(q),
                    esz: Size::S,
                };
                let [_, u, _] = self.vector_scratch();
                // A complex number is as wide as a double.
                self.spread_lane(Size::D, u, vm, idx);
                if !q {
                    self.vector1(VMOVQ, u, u);
                }
                self.accumulate_complex(rot, shape, vd, vn, u);
            }
            Inst::Fcvtl { esz, q, vd, vn } => self.lengthen_floats(esz, q, vd, vn),
            Inst::VNarrow {
                op: VNarrowOp::Fcvtn,
                esz,
                lanes,
                vd,
                vn,
            } => self.shorten_floats(esz, lanes == Lanes::Full, vd, vn),
            Inst::VNarrow {
                op: VNarrowOp::Bfcvtn,
                ..
            } => return self.brain_float(inst),
            Inst::VFixed {
                to_int: false,
                signed,
                esz: esz @ (Size::S | Size::D),
                lanes,
                vd,
                vn,
                fbits,
            } => self.lanes_from_integers(signed, Shape { lanes, esz }, fbits, vd, vn),
            Inst::VFixed {
                to_int: true,
                signed,
                esz: esz @ (Size::S | Size::D),
                lanes,
                vd,
                vn,
                fbits,
            } => {
                let shape = Shape { lanes, esz };
                match (signed, esz) {
                    (true, _) => self.lanes_to_signed(None, shape, fbits, vd, vn),
                    (_, Size::S) => self.lanes_to_unsigned(Round::Z, shape, fbits, vd, vn),
                    _ => self.doubles_to_unsigned(Round::Z, shape, fbits, vd, vn),
                }
            }
            _ => return self.rare_float(inst),
        }
        Ok(())
    }

    /// What the runtime does each time.
    fn rare_float(&mut self, inst: &Inst) -> Done {
        let known = match *inst {
            Inst::V3 { op, .. } | Inst::VElem { op, .. } => matches!(
                op,
                V3Op::Fmaxnm
                    | V3Op::Fminnm
                    | V3Op::Fmaxnmp
                    | V3Op::Fminnmp
                    | V3Op::Fmla
                    | V3Op::Fmls
                    | V3Op::Fadd
                    | V3Op::Fsub
                    | V3Op::Faddp
                    | V3Op::Fabd
                    | V3Op::Fmulx
                    | V3Op::Fmul
                    | V3Op::Fdiv
                    | V3Op::Fcmeq
                    | V3Op::Fcmge
                    | V3Op::Fcmgt
                    | V3Op::Facge
                    | V3Op::Facgt
                    | V3Op::Fmax
                    | V3Op::Fmin
                    | V3Op::Fmaxp
                    | V3Op::Fminp
                    | V3Op::Frecps
                    | V3Op::Frsqrts
                    | V3Op::Bfdot
                    | V3Op::Bfmmla
                    | V3Op::Bfmlalb
                    | V3Op::Bfmlalt
                    | V3Op::Fmlal
                    | V3Op::Fmlal2
                    | V3Op::Fmlsl
                    | V3Op::Fmlsl2
            ),
            Inst::V2 { op, .. } => is_float(op),
            Inst::VNarrow { op, .. } => {
                matches!(op, VNarrowOp::Fcvtn | VNarrowOp::Fcvtxn | VNarrowOp::Bfcvtn)
            }
            Inst::VAcross { op, .. } => matches!(
                op,
                VAcrossOp::Fmaxv | VAcrossOp::Fminv | VAcrossOp::Fmaxnmv | VAcrossOp::Fminnmv
            ),
            Inst::VPair { op, .. } => op != VPairOp::Addp,
            Inst::VFixed { .. }
            | Inst::Fcvtl { .. }
            | Inst::Fcadd { .. }
            | Inst::Fcmla { .. }
            | Inst::FcmlaElem { .. } => true,
            _ => false,
        };
        if !known {
            return Err(Uncovered);
        }
        self.operate();
        Ok(())
    }

    // ------------------------------------------------------------------ operands and results

    /// Whether the register is known to be zero above the lanes, or comes that way from the vCPU.
    fn is_clear(&self, register: V, shape: Shape) -> bool {
        match shape.lanes {
            Lanes::Full => true,
            Lanes::Low => {
                self.vector_home(register).is_none() || self.vector_is_low(register, Size::D)
            }
            Lanes::One => self.is_clean(register, shape.esz),
        }
    }

    /// A host register with the lanes: the register's home, not to be written, or `scratch`. Above 64
    /// bits it is zero; above a single lane it may be anything.
    pub(super) fn source(&mut self, register: V, shape: Shape, scratch: Xmm) -> Xmm {
        match shape.lanes {
            Lanes::Full => self.vector_read(register, scratch),
            Lanes::One => self.vector_read_low(register, shape.esz, scratch),
            Lanes::Low if self.is_clear(register, shape) => {
                self.vector_read_low(register, Size::D, scratch)
            }
            Lanes::Low => {
                let from = self.vector_operand(register);
                self.vector1(VMOVQ, scratch, from);
                scratch
            }
        }
    }

    /// The same as an operand, which may be memory.
    fn second(&mut self, register: V, shape: Shape, scratch: Xmm) -> Vm {
        match shape.lanes {
            Lanes::Low => self.source(register, shape, scratch).into(),
            _ => self.vector_operand(register),
        }
    }

    /// One lane of a register, in all lanes: in a register not to be written, which is the second scratch
    /// register or the lane's own.
    pub(super) fn element(&mut self, shape: Shape, from: V, lane: u8) -> Xmm {
        let [_, u, _] = self.vector_scratch();
        let Shape { lanes, esz } = shape;
        if lanes == Lanes::One && lane == 0 {
            return self.vector_read_low(from, esz, u);
        }
        // Mostly several instructions in a row have the same factor.
        let spread = Spread::Lane {
            from,
            lane,
            esz,
            lanes,
        };
        if !self.vector_has_spread(spread) {
            self.spread_lane(esz, u, from, lane);
            if lanes == Lanes::Low {
                self.vector1(VMOVQ, u, u);
            }
            self.vector_spread_is(spread);
        }
        u
    }

    /// Where a result can go: to its register, if it is `direct`, or a scratch register.
    fn place_for(&self, vd: V, direct: bool) -> Xmm {
        let [t, ..] = self.vector_scratch();
        if direct { self.vector_dest(vd, t) } else { t }
    }

    /// The register = `value`, which is in a scratch register or already there. `clear`: it is zero
    /// above the lanes.
    pub(super) fn write_lanes(&mut self, vd: V, shape: Shape, value: Xmm, clear: bool) {
        let size = match shape.lanes {
            Lanes::Full => Size::Q,
            Lanes::Low => Size::D,
            Lanes::One => shape.esz,
        };
        if clear {
            self.vector_write_low(vd, size, value);
        } else {
            self.vector_end(vd, size, value);
        }
    }

    /// `to` = ones where the comparison holds, a scratch register, as `a` and `b` have to be where there
    /// are 32: the instruction knows 16.
    pub(super) fn compare_into(
        &mut self,
        shape: Shape,
        predicate: u8,
        to: Xmm,
        a: Xmm,
        b: impl Into<Vm>,
    ) {
        self.asm.vector_imm(shape.of(CMP), to, a, b, predicate);
    }

    /// Leaves it to the runtime if any lane of `mask` is set.
    fn rare_if_any(&mut self, shape: Shape, mask: Xmm) {
        let op = shape.packed(VMOVMSKPS, VMOVMSKPD);
        self.asm.general_from(op, Width::B32, RAX, mask);
        if shape.lanes == Lanes::One {
            self.asm.test_imm(Width::B32, RAX, 1);
        } else {
            self.asm.test(Width::B32, RAX, RAX);
        }
        self.rare_if(Cc::Ne);
    }

    /// Whether results are looked at: FPCR is not in its default state.
    pub(super) fn is_checked(&self) -> bool {
        self.ctx.has(Ctx::FP_FLUSH) || self.ctx.has(Ctx::FP_ONE_NAN)
    }

    /// The checks of the module above, on a scratch register. `tiny`: a result may be the smallest normal number. Where one is, or a NaN if
    /// only one may come out, the instruction is done [again](Emitter::is_again), and this gives it the NaN then. Overwrites the last two
    /// scratch registers.
    pub(super) fn check_lanes(&mut self, shape: Shape, value: Xmm, tiny: bool) {
        if self.is_again() {
            self.settle_nans(shape, value, tiny);
        } else if let Some(is_odd) = self.look_at_results(shape, value, tiny) {
            self.again_if(is_odd);
        }
    }

    /// The same for an instruction that has no other code for it: the runtime does it.
    pub(super) fn check_or_leave_lanes(&mut self, shape: Shape, value: Xmm, tiny: bool) {
        if let Some(is_odd) = self.look_at_results(shape, value, tiny) {
            self.rare_if(is_odd);
        }
    }

    /// Leaves it to the runtime if this operand is a NaN and only one may come out.
    pub(super) fn leave_nan(&mut self, size: Size, value: Xmm) {
        self.check_or_leave_lanes(Shape::one(size), value, false);
    }

    /// What holds where there is something to see to. Overwrites the second scratch register.
    fn look_at_results(&mut self, shape: Shape, value: Xmm, tiny: bool) -> Option<Cc> {
        let [_, u, _] = self.vector_scratch();
        let tiny = tiny && self.flushes();
        if !tiny && !self.one_nan() {
            return None;
        }
        let smallest = power(shape.esz, least(shape.esz));
        if shape.lanes == Lanes::One {
            let op = shape.packed(VUCOMISS, VUCOMISD);
            if !tiny {
                self.asm.vector_flags(op, value, value);
                return Some(Cc::P);
            }
            let digits = self.asm.constant((sign(shape.esz) - 1).into());
            let smallest = self.asm.constant(smallest.into());
            self.asm.vector(VANDPS, u, value, digits);
            self.asm.vector_flags(op, u, smallest);
            // Or a NaN.
            return Some(Cc::E);
        }
        if tiny {
            let digits = self.asm.constant(splat(shape.esz, sign(shape.esz) - 1));
            let smallest = self.asm.constant(splat(shape.esz, smallest));
            self.asm.vector(VANDPS, u, value, digits);
            self.compare_into(shape, EQUAL_OR_UNORDERED, u, u, smallest);
        } else {
            self.compare_into(shape, UNORDERED, u, value, value);
        }
        self.lanes_to_general(shape, RAX, u);
        self.asm.test(Width::B32, RAX, RAX);
        Some(Cc::Ne)
    }

    /// Traps if a lane of either is a NaN, also a quiet one, where what x86 makes of it is not ARM's.
    /// Overwrites `scratch`.
    pub(super) fn trap_nans(&mut self, shape: Shape, scratch: Xmm, a: Xmm, b: Vm) {
        let high = matches!(b, Vm::Reg(b) if b.0 >= 16);
        if a.0 < 16 && !high {
            return self.compare_into(shape, LESS, scratch, a, b);
        }
        let op = shape.of(CMP).into_mask(shape.esz == Size::D);
        self.asm.vector_mask_imm(op, a, b, LESS);
    }

    /// Traps for a denormal operand where the instructions for the operation don't. Overwrites the second
    /// scratch register.
    pub(super) fn look_at_lanes(&mut self, shape: Shape, value: Xmm) {
        let [_, u, _] = self.vector_scratch();
        if !self.flushes() {
            return;
        }
        if value.0 < 16 {
            return self.compare_into(shape, EQUAL, u, value, value);
        }
        let op = shape.of(CMP).into_mask(shape.esz == Size::D);
        self.asm.vector_mask_imm(op, value, value, EQUAL);
    }

    /// x86 tells nothing of a denormal operand beside a NaN. Nor does code here for one lane, but where another lane traps for its
    /// result, the runtime does all lanes and tells of it. x86's mode for results takes that trap away. So when a sum, a difference
    /// or a quotient has a NaN, all is done [again](Emitter::is_again) with a look at the operands. A product with one goes to the runtime.
    /// Overwrites the last two scratch registers.
    fn look_beside_nans(&mut self, shape: Shape, value: Xmm) {
        // With FPCR.DN each NaN goes to the runtime.
        let is_seen = self.one_nan() || self.is_again();
        if !self.flushes() || shape.lanes == Lanes::One || is_seen {
            return;
        }
        let [_, u, _] = self.vector_scratch();
        self.compare_into(shape, UNORDERED, u, value, value);
        let op = shape.packed(VMOVMSKPS, VMOVMSKPD);
        self.asm.general_from(op, Width::B32, RAX, u);
        self.asm.test(Width::B32, RAX, RAX);
        self.again_if(Cc::Ne);
    }

    /// With FPCR.FZ set, traps for a denormal operand, also beside a NaN in the other register, until FPSR has told of one. Overwrites the last
    /// scratch register.
    pub(super) fn look_at_operands(&mut self, shape: Shape, n: Xmm, m: Vm) {
        if !self.flushes() {
            return;
        }
        let [_, _, w] = self.vector_scratch();
        for from in [n.into(), m] {
            self.vector1(VMOVAPS, w, from);
            self.compare_into(shape, EQUAL, w, w, w);
        }
    }

    /// `to` = ones where a lane is no zero, and without its sign below 2 to the power of `exponent`. No number traps here.
    fn between_zero_and(&mut self, exponent: i32, shape: Shape, to: Xmm, n: Xmm) {
        // The sign bit minus a magnitude, as numbers with a sign: 0 wraps to the least one, and the
        // smallest magnitudes are above all others.
        let sign = sign(shape.esz);
        let digits = self.asm.constant(splat(shape.esz, sign - 1));
        let minus_one = self.asm.constant(u128::MAX);
        let limit = sign - power(shape.esz, exponent);
        let limit = self.asm.constant(splat(shape.esz, limit));
        self.asm.vector(VPANDN, to, n, digits);
        let subtract = shape.packed(VPSUBD, VPSUBQ);
        self.asm.vector(subtract, to, to, minus_one);
        let greater = shape.packed(VPCMPGTD, VPCMPGTQ);
        self.asm.vector(greater, to, to, limit);
    }

    // ------------------------------------------------------------------ arithmetic

    /// `op` of each two lanes. `clear`: `n` is zero above them.
    fn calculate(&mut self, op: Float, shape: Shape, vd: V, n: Xmm, m: Vm, clear: bool) {
        let checked = self.is_checked();
        let is_sum = op.all[0] != VMULPS;
        if self.is_again() {
            let [t, ..] = self.vector_scratch();
            self.look_at_operands(shape, n, m);
            let lanes = match shape.lanes {
                // Each is there twice.
                Lanes::Low if op.all[0] == VDIVPS => Lanes::Full,
                lanes => lanes,
            };
            let all = Shape { lanes, ..shape };
            self.calculate_any(op, all, n, m);
            self.settle_nans(all, t, !is_sum);
            return self.write_lanes(vd, shape, t, shape.lanes == Lanes::Full);
        }
        if self.has_met(self.word()) {
            self.look_for_invalid(op, shape, n, m);
        }
        // Zeros of 64 bits stay zeros, but for a difference that is rounded down: that is -0.
        let clear = match shape.lanes {
            Lanes::Full => true,
            Lanes::Low => op.all[0] != VSUBPS && op.all[0] != VDIVPS,
            Lanes::One => clear,
        };
        let to = self.place_for(vd, clear && !checked);
        self.asm.vector(shape.of(op), to, n, m);
        if is_sum {
            self.look_beside_nans(shape, to);
        }
        self.check_lanes(shape, to, !is_sum);
        self.write_lanes(vd, shape, to, clear);
    }

    fn each(&mut self, op: Float, shape: Shape, vd: V, vn: V, vm: V) {
        let [t, u, _] = self.vector_scratch();
        if op.all[0] == VDIVPS && shape.lanes == Lanes::Low {
            // Zero by zero is invalid.
            let (n, m) = (self.vector_operand(vn), self.vector_operand(vm));
            self.vector1(VMOVDDUP, t, n);
            self.vector1(VMOVDDUP, u, m);
            return self.calculate(op, shape, vd, t, u.into(), false);
        }
        let clear = self.is_clear(vn, shape);
        let n = self.source(vn, shape, t);
        let m = self.second(vm, shape, u);
        let bits = number_bits(shape.lanes, shape.esz);
        // Where what is invalid doesn't trap, a NaN may come of numbers.
        let known = self.vector_has_numbers(vn, bits)
            && self.vector_has_numbers(vm, bits)
            && !self.has_met(self.word());
        let is_product = op.all[0] == VMULPS;
        let than = is_product.then(|| self.factors_no_smaller(shape.esz, vn, vm));
        self.calculate(op, shape, vd, n, m, clear);
        self.numbers_from(known, shape, vd);
        self.product_is_no_smaller(vd, than.flatten());
    }

    /// FABD.
    fn difference(&mut self, shape: Shape, vd: V, vn: V, vm: V) {
        let [t, u, _] = self.vector_scratch();
        let n = self.source(vn, shape, t);
        let m = self.second(vm, shape, u);
        if self.is_again() {
            self.look_at_operands(shape, n, m);
            self.calculate_any(SUB, shape, n, m);
        } else {
            if self.has_met(self.word()) {
                self.look_for_invalid(SUB, shape, n, m);
            }
            self.asm.vector(shape.of(SUB), t, n, m);
            self.look_beside_nans(shape, t);
        }
        self.check_lanes(shape, t, false);
        // Of one lane, what is beside it goes too.
        let digits = match shape.lanes {
            Lanes::One => u128::from(sign(shape.esz) - 1),
            _ => splat(shape.esz, sign(shape.esz) - 1),
        };
        let digits = self.asm.constant(digits);
        let to = self.vector_dest(vd, t);
        self.asm.vector(VANDPS, to, t, digits);
        self.write_lanes(vd, shape, to, true);
    }

    /// Both ways round, for two zeros. A NaN is an invalid operand.
    fn extreme_of(&mut self, largest: bool, shape: Shape, to: Xmm, n: Xmm, m: Xmm) {
        let [_, u, w] = self.vector_scratch();
        let op = shape.of(if largest { MAX } else { MIN });
        self.asm.vector(op, w, n, m);
        self.asm.vector(op, u, m, n);
        self.asm
            .vector(if largest { VANDPS } else { VORPS }, to, w, u);
    }

    fn extremes(&mut self, largest: bool, to_numbers: bool, shape: Shape, vd: V, from: [V; 2]) {
        if self.meets_nans() {
            return self.extremes_and_nans(largest, to_numbers, shape, vd, from);
        }
        let [t, u, _] = self.vector_scratch();
        let n = self.source(from[0], shape, t);
        let m = self.source(from[1], shape, u);
        self.write_extremes(largest, shape, vd, from, [n, m]);
    }

    /// The same of numbers. `n` and `m` have the lanes of the two registers.
    pub(super) fn write_extremes(
        &mut self,
        largest: bool,
        shape: Shape,
        vd: V,
        [vn, vm]: [V; 2],
        [n, m]: [Xmm; 2],
    ) {
        let clear = match shape.lanes {
            Lanes::One => {
                let (n, m) = (self.is_clear(vn, shape), self.is_clear(vm, shape));
                if largest { n || m } else { n && m }
            }
            _ => true,
        };
        let to = self.place_for(vd, clear);
        self.extreme_of(largest, shape, to, n, m);
        self.write_lanes(vd, shape, to, clear);
    }

    /// `n` as an operand, once a NaN in it or in the lanes of `a` has trapped, as ARM takes the addend's
    /// first and x86 last. Overwrites the last scratch register, and may give it.
    fn first_factor(&mut self, shape: Shape, a: Xmm, vn: V) -> Vm {
        let [_, _, w] = self.vector_scratch();
        let direct = shape.lanes != Lanes::Low
            || self.vector_home(vn).is_some() && self.vector_is_low(vn, Size::D);
        // The checks see any NaN.
        let trapped = !self.is_checked();
        let n = self.vector_operand(vn);
        if direct {
            if trapped {
                self.trap_nans(shape, w, a, n);
            }
            return n;
        }
        if trapped {
            self.vector1(VMOVQ, w, n);
            self.trap_nans(shape, w, a, w.into());
        }
        self.vector1(VMOVQ, w, n);
        w.into()
    }

    /// FMLA and FMLS. `m` is not the first or the last scratch register, and has these lanes of a register.
    ///
    /// ARM takes the addend's NaN first, and makes one of its own of zero times infinity whatever the addend
    /// is; x86 takes the addend's last, and before it would make one. So the addend has to be none, and of
    /// the factors ARM's first has to be x86's, or one of them no NaN either. ARM also changes the sign of
    /// `n` in FMLS. A comparison sees to that where the instructions before don't. It has room for the
    /// addend of the next instruction, which then needs none.
    fn accumulate_lanes(&mut self, minus: bool, shape: Shape, vd: V, vn: V, m: (Xmm, V, u8)) {
        let [t, _, w] = self.vector_scratch();
        let bits = number_bits(shape.lanes, shape.esz);
        let (m, vm, lanes) = m;
        let clear = self.is_clear(vd, shape);
        let clear = clear && !(minus && shape.lanes == Lanes::Low);
        let a = self.source(vd, shape, t);
        // If it traps, it has written nothing.
        let sum = if clear && !self.is_checked() { a } else { t };
        self.asm.vector_copy(sum, a);
        let direct = shape.lanes != Lanes::Low
            || self.vector_home(vn).is_some() && self.vector_is_low(vn, Size::D);
        let from = self.vector_operand(vn);
        let n = if direct { from } else { w.into() };
        let first = matches!(n, Vm::Reg(_));

        let [known_a, known_n] = [vd, vn].map(|v| self.vector_has_numbers(v, bits));
        let known_m = self.vector_has_numbers(vm, lanes);
        let factor = known_n || first && !minus;
        let enough = known_a && factor;
        if !direct {
            self.vector1(VMOVQ, w, from);
        }
        // The checks see any NaN.
        if !enough && self.meets_nans() && !self.is_checked() {
            self.look_for_nans(shape, sum, n);
            if !direct {
                self.vector1(VMOVQ, w, from);
            }
        } else if !self.is_checked() && !enough {
            let next = self.next_addend(shape, vd).filter(|_| factor);
            let other = next.map_or(n, |(_, home)| home.into());
            self.trap_nans(shape, w, sum, other);
            self.vector_numbers_are(vd, bits);
            self.vector_numbers_are(next.map_or(vn, |(next, _)| next), bits);
            if !direct {
                self.vector1(VMOVQ, w, from);
            }
        }
        let all = known_m && [vd, vn].map(|v| self.vector_has_numbers(v, bits)) == [true; 2];
        let op = shape.of(if minus { NMADD } else { MADD });
        match n {
            Vm::Reg(n) => self.asm.vector(op, sum, n, m),
            n => self.asm.vector(op, sum, m, n),
        }
        self.check_lanes(shape, sum, true);
        self.write_lanes(vd, shape, sum, clear);
        self.numbers_from(all, shape, vd);
    }

    /// What the next instruction adds to, if that is another of the kind on as many lanes, and nothing is
    /// known of it.
    fn next_addend(&self, shape: Shape, vd: V) -> Option<(V, Xmm)> {
        let (next, lanes, esz) = match self.next()? {
            Inst::V3 {
                op: V3Op::Fmla | V3Op::Fmls,
                esz,
                lanes,
                vd,
                ..
            }
            | Inst::VElem {
                op: V3Op::Fmla | V3Op::Fmls,
                esz,
                lanes,
                vd,
                ..
            } => (vd, lanes, esz),
            _ => return None,
        };
        let same = lanes == Lanes::Full && shape.lanes == lanes && shape.esz == esz;
        let bits = number_bits(lanes, esz);
        let home = self.vector_home(next)?;
        (same && next != vd && !self.vector_has_numbers(next, bits)).then_some((next, home))
    }

    /// An instruction for numbers has written `vd`, of which all operands were known to be no NaN, or not.
    /// Then the result is none, as making one traps.
    fn numbers_from(&mut self, known: bool, shape: Shape, vd: V) {
        if known && !self.is_checked() {
            // Above are zeros.
            let above =
                !number_bits(shape.lanes, shape.esz) & if shape.esz == Size::S { 15 } else { 0x30 };
            self.vector_numbers_are(vd, number_bits(shape.lanes, shape.esz) | above);
        }
    }

    /// The constant for each lane that counts, and zeros elsewhere.
    pub(super) fn lanes_of(&mut self, shape: Shape, value: u64) -> Vm {
        let all = splat(shape.esz, value);
        let bits = match shape.lanes {
            Lanes::Full => 128,
            Lanes::Low => 64,
            Lanes::One => shape.esz.bits(),
        };
        self.asm.constant(all & u128::MAX >> (128 - bits))
    }

    /// Two factors that are no NaN. Where the instruction has often met zero and infinity, whose product x86 calls invalid, they come in the
    /// last two scratch registers, and both are zero in the lanes where one is. Code that divides colours by their opacity meets them at each
    /// point that nothing is to be seen of. Overwrites the first scratch register.
    fn zero_together(&mut self, shape: Shape, n: Xmm, m: Xmm) -> [Xmm; 2] {
        if !self.has_met(self.word()) {
            return [n, m];
        }
        let [t, u, w] = self.vector_scratch();
        for (other, factor, to) in [(n, m, u), (u, n, w)] {
            let other = if other.0 < 16 {
                other
            } else {
                self.vector1(VMOVAPS, t, other);
                t
            };
            let zero = self.asm.constant(0);
            self.compare_into(shape, EQUAL, t, other, zero);
            self.asm.vector(VPANDN, to, t, factor);
        }
        [w, u]
    }

    /// Whether this FSQRT is done by [this](Emitter::roots_of_any).
    pub(super) fn meets_negatives(&self) -> bool {
        self.has_met(self.word())
    }

    /// FSQRT where it has often met numbers below zero, whose roots x86 calls invalid. Of these it takes the root of zero, and puts ARM's
    /// NaN into the lane. Compilers draw the root out of `sqrt(d > 0 ? d : 0)`, so a ray that misses a ball comes by here.
    pub(super) fn roots_of_any(&mut self, shape: Shape, vd: V, vn: V) {
        let [t, u, w] = self.vector_scratch();
        let mut n = self.source(vn, shape, w);
        if n.0 >= 16 {
            self.vector1(VMOVAPS, w, n);
            n = w;
        }
        let zero = self.asm.constant(0);
        self.compare_into(shape, LESS_QUIET, t, n, zero);
        self.asm.vector(VPANDN, u, t, n);
        self.vector1(shape.of(SQRT), u, u);
        // All of the exponent, and the first digit.
        let digits = if shape.esz == Size::S { 22 } else { 51 };
        let nan = self.lanes_of(shape, sign(shape.esz) - (1 << digits));
        self.asm.vector(VPAND, w, t, nan);
        self.asm.vector(VPOR, u, u, w);
        if shape.lanes == Lanes::One && self.flags_wait() {
            self.tell_invalid_beside_flags(t, w);
        } else {
            let signs = shape.packed(VMOVMSKPS, VMOVMSKPD);
            self.asm.general_from(signs, Width::B32, RAX, t);
            self.tell_invalid_if(shape);
        }
        // This leaves EFLAGS as they are too.
        self.asm.vector_copy(t, u);
        self.settle_nans(shape, t, false);
        self.write_lanes(vd, shape, t, shape.lanes != Lanes::One);
    }

    /// Notes in FPSR that an operation was invalid if the lowest lane of `t` is all ones, and not if it is zero. Overwrites `t` and `w`.
    /// EFLAGS stays: compilers put the root of a ray between the comparison that says if it meets a ball and its reader.
    fn tell_invalid_beside_flags(&mut self, t: Xmm, w: Xmm) {
        let fpsr = Mem::state(core::mem::offset_of!(state::Cpu, fpsr));
        self.vector_shift(SRLD, t, t, 31);
        // The four bytes alone, which were stored just now.
        self.asm.vector(VMOVD, w, Xmm(0), fpsr);
        self.asm.vector(VPOR, t, t, w);
        self.asm.vector_store(VMOVD_STORE, fpsr, t);
    }

    /// Notes in FPSR that an operation was invalid if `eax` has the bit of any lane. Overwrites it.
    fn tell_invalid_if(&mut self, shape: Shape) {
        if shape.lanes == Lanes::One {
            self.asm.alu_imm(Width::B32, Alu::And, RAX, 1);
        } else {
            // There are at most four bits.
            self.asm.alu_imm(Width::B32, Alu::Add, RAX, 15);
            self.asm.shift(Width::B32, Shift::Shr, RAX, 4);
        }
        let fpsr = Mem::state(core::mem::offset_of!(state::Cpu, fpsr));
        self.asm.alu_to(Width::B32, Alu::Or, fpsr, RAX);
    }

    /// FRECPS: 2 - n * m. Zero times infinity is invalid for x86, and then the runtime makes it 0, or [this](Emitter::zero_together). A NaN
    /// in `n` changes its sign on ARM.
    fn reciprocal_step(&mut self, shape: Shape, vd: V, vn: V, vm: V) {
        let [t, u, w] = self.vector_scratch();
        let n = self.source(vn, shape, w);
        let m = self.source(vm, shape, u);
        let ([n, m], known) = self.step_of_numbers(shape, [(vn, n), (vm, m)]);
        let [n, m] = self.zero_together(shape, n, m);
        let two = self.lanes_of(shape, power(shape.esz, 1));
        self.vector1(VMOVAPS, t, two);
        self.asm.vector(shape.of(NMADD), t, n, m);
        self.nans_of_step(shape, [vn, vm]);
        let clear = match shape.lanes {
            Lanes::Full => true,
            Lanes::Low => false,
            Lanes::One => !self.is_again(),
        };
        self.write_lanes(vd, shape, t, clear);
        self.numbers_from(known, shape, vd);
    }

    /// FRSQRTS: half of 3 - n * m, rounded once. So it is 1.5 less one factor times half of the other. But where that half is a
    /// denormal number, it can be short of a bit, and with FPCR.FZ set it would be zero. So half is taken of the second factor if that is
    /// known to be large enough, as in a step of Newton's, which has the estimate there, and else of the first, after a look at it.
    fn root_step(&mut self, shape: Shape, vd: V, vn: V, vm: V) {
        let [t, u, w] = self.vector_scratch();
        let n = self.source(vn, shape, w);
        let m = self.source(vm, shape, u);
        let ([n, m], known) = self.step_of_numbers(shape, [(vn, n), (vm, m)]);
        let half = self.lanes_of(shape, power(shape.esz, -1));
        let factors = if shape.esz == Size::S && self.vector_no_smaller(vm).is_some() {
            self.asm.vector(shape.of(MUL), u, m, half);
            [n, u]
        } else {
            self.between_zero_and(least(shape.esz) + 1, shape, t, n);
            self.rare_if_any(shape, t);
            self.asm.vector(shape.of(MUL), w, n, half);
            [w, m]
        };
        let [n, m] = self.zero_together(shape, factors[0], factors[1]);
        let from = self.lanes_of(shape, one_and_a_half(shape.esz));
        self.vector1(VMOVAPS, t, from);
        self.asm.vector(shape.of(NMADD), t, n, m);
        self.nans_of_step(shape, [vn, vm]);
        let clear = match shape.lanes {
            Lanes::Full => true,
            Lanes::Low => false,
            Lanes::One => !self.is_again(),
        };
        self.write_lanes(vd, shape, t, clear);
        self.numbers_from(known, shape, vd);
        if shape.esz == Size::S {
            // The product has 48 digits, so what is left of 3 is zero or no less than 2^-46.
            self.vector_is_no_smaller(vd, 47);
        }
    }

    /// [Traps](Emitter::trap_nans) for a NaN in one of two registers with these values, unless none is known to be there. Whether that is
    /// known then: if so, the result is a number too.
    pub(super) fn trap_unknown_nans(
        &mut self,
        shape: Shape,
        scratch: Xmm,
        of: [(V, Xmm); 2],
    ) -> bool {
        let [(vn, n), (vm, m)] = of;
        let bits = number_bits(shape.lanes, shape.esz);
        if self.vector_has_numbers(vn, bits) && self.vector_has_numbers(vm, bits) {
            return true;
        }
        self.trap_nans(shape, scratch, n, m.into());
        if self.is_checked() {
            return false;
        }
        self.vector_numbers_are(vn, bits);
        self.vector_numbers_are(vm, bits);
        true
    }

    /// `vd` has got the product of two registers of which this is [known](Emitter::factors_no_smaller).
    pub(super) fn product_is_no_smaller(&mut self, vd: V, than: Option<u8>) {
        if let Some(than) = than {
            self.vector_is_no_smaller(vd, than);
        }
    }

    /// What a product of singles is [no smaller than](Emitter::vector_no_smaller), if it is not zero and both factors are known to be large
    /// enough for a product that is no denormal number, nor has a half that is one.
    pub(super) fn factors_no_smaller(&self, esz: Size, vn: V, vm: V) -> Option<u8> {
        if esz != Size::S {
            return None;
        }
        let n = self.vector_no_smaller(vn)?;
        let than = n.checked_add(self.vector_no_smaller(vm)?)?;
        (than <= 125).then_some(than)
    }

    // ------------------------------------------------------------------ neighbours

    /// FADDP and its kind: `n`'s pairs, then `m`'s.
    fn pairs(&mut self, op: V3Op, shape: Shape, vd: V, vn: V, vm: V) {
        let [t, u, _] = self.vector_scratch();
        let n = self.vector_read(vn, t);
        let m = self.vector_operand(vm);
        match (shape.esz, shape.lanes) {
            (Size::D, _) => {
                self.asm.vector(VUNPCKHPD, u, n, m);
                self.asm.vector(VUNPCKLPD, t, n, m);
            }
            (_, Lanes::Full) => {
                self.asm.vector_imm(VSHUFPS, u, n, m, 0b11_01_11_01);
                self.asm.vector_imm(VSHUFPS, t, n, m, 0b10_00_10_00);
            }
            _ => {
                self.asm.vector(VUNPCKLPS, t, n, m);
                self.vector_shift(SRLDQ, u, t, 8);
                self.vector1(VMOVQ, t, t);
            }
        }
        if op == V3Op::Faddp {
            return self.calculate(ADD, shape, vd, t, u.into(), true);
        }
        let largest = matches!(op, V3Op::Fmaxp | V3Op::Fmaxnmp);
        let to = self.vector_dest(vd, t);
        self.extreme_of(largest, shape, to, t, u);
        self.write_lanes(vd, shape, to, true);
    }

    /// The two lanes of a register to one.
    fn pair_to_one(&mut self, op: VPairOp, esz: Size, vd: V, vn: V) -> Done {
        let [t, u, _] = self.vector_scratch();
        let shape = Shape {
            lanes: Lanes::One,
            esz,
        };
        let largest = match op {
            VPairOp::Faddp => None,
            VPairOp::Fmaxp | VPairOp::Fmaxnmp => Some(true),
            VPairOp::Fminp | VPairOp::Fminnmp => Some(false),
            VPairOp::Addp => return Err(Uncovered),
        };
        let clear = self.is_clear(vn, shape);
        let n = self.vector_read_low(vn, esz, t);
        let from = self.vector_operand(vn);
        match esz {
            Size::S => self.vector1(VMOVSHDUP, u, from),
            _ => self.vector1_imm(VPERMILPD, u, from, 0b11),
        }
        match largest {
            None => self.calculate(ADD, shape, vd, n, u.into(), clear),
            Some(largest) => {
                self.extreme_of(largest, shape, t, n, u);
                self.write_lanes(vd, shape, t, false);
            }
        }
        Ok(())
    }

    /// FMAXV and its kind, of four lanes: of neighbours first, as the architecture does it.
    fn extreme_across(&mut self, largest: bool, vd: V, vn: V) {
        let [t, u, _] = self.vector_scratch();
        let shape = |lanes| Shape {
            lanes,
            esz: Size::S,
        };
        let n = self.vector_read(vn, t);
        self.vector1(VMOVSHDUP, u, n);
        self.extreme_of(largest, shape(Lanes::Full), t, n, u);
        self.asm.vector(VUNPCKHPD, u, t, t);
        self.extreme_of(largest, shape(Lanes::One), t, t, u);
        self.write_lanes(vd, shape(Lanes::One), t, false);
    }

    // ------------------------------------------------------------------ complex numbers

    /// The sign bits of every second lane, from `first` on.
    fn alternate_signs(&mut self, shape: Shape, first: u32) -> Vm {
        let bits = shape.esz.bits();
        let pair = u128::from(sign(shape.esz)) << (first * bits);
        let all = if bits == 32 { pair | pair << 64 } else { pair };
        let mask = if shape.lanes == Lanes::Low {
            u128::from(u64::MAX)
        } else {
            u128::MAX
        };
        self.asm.constant(all & mask)
    }

    /// `to` = `from` with real and imaginary parts exchanged.
    fn exchange_parts(&mut self, shape: Shape, to: Xmm, from: impl Into<Vm>) {
        match shape.esz {
            Size::S => self.vector1_imm(VPERMILPS, to, from, 0b10_11_00_01),
            _ => self.vector1_imm(VPERMILPD, to, from, 0b01),
        }
    }

    /// FCADD: plus `m` times i, or times -i.
    fn add_turned(&mut self, rot: u8, shape: Shape, vd: V, vn: V, vm: V) {
        let [t, u, _] = self.vector_scratch();
        let m = self.second(vm, shape, u);
        self.exchange_parts(shape, u, m);
        let signs = self.alternate_signs(shape, u32::from(rot == 3));
        self.asm.vector(VXORPS, u, u, signs);
        let n = self.source(vn, shape, t);
        self.calculate(ADD, shape, vd, n, u.into(), true);
    }

    /// FCMLA: plus one part of `n` times `m`, or times `m` times i, with a sign. `m` is no scratch
    /// register but the second.
    fn accumulate_complex(&mut self, rot: u8, shape: Shape, vd: V, vn: V, m: Xmm) {
        let [t, u, w] = self.vector_scratch();
        let mut factor = m;
        if rot & 1 != 0 {
            self.exchange_parts(shape, u, factor);
            factor = u;
        }
        let signs = match rot {
            0 => None,
            1 => Some(self.alternate_signs(shape, 0)),
            2 => Some(self.lanes_of(shape, sign(shape.esz))),
            _ => Some(self.alternate_signs(shape, 1)),
        };
        if let Some(signs) = signs {
            self.asm.vector(VXORPS, u, factor, signs);
            factor = u;
        }
        let a = self.source(vd, shape, t);
        self.asm.vector_copy(t, a);
        let n = self.first_factor(shape, t, vn);
        match (shape.esz, rot & 1) {
            (Size::S, 0) => self.vector1(VMOVSLDUP, w, n),
            (Size::S, _) => self.vector1(VMOVSHDUP, w, n),
            (_, 0) => self.vector1(VMOVDDUP, w, n),
            _ => self.vector1_imm(VPERMILPD, w, n, 0b11),
        }
        self.asm.vector(shape.of(MADD), t, w, factor);
        self.check_or_leave_lanes(shape, t, true);
        self.write_lanes(vd, shape, t, true);
    }

    // ------------------------------------------------------------------ comparisons

    /// Two registers that the comparison knows, with their signs cleared if it is of magnitudes.
    fn compare_floats(
        &mut self,
        order: Order,
        magnitudes: bool,
        shape: Shape,
        vd: V,
        vn: V,
        vm: V,
    ) {
        let [t, u, _] = self.vector_scratch();
        let mut n = self.source(vn, shape, t);
        let mut m = self.source(vm, shape, u);
        if magnitudes {
            let digits = self.lanes_of(shape, sign(shape.esz) - 1);
            self.asm.vector(VANDPS, t, n, digits);
            self.asm.vector(VANDPS, u, m, digits);
            (n, m) = (t, u);
        }
        self.write_comparison(order, shape, vd, n, m);
    }

    fn write_comparison(&mut self, order: Order, shape: Shape, vd: V, n: Xmm, m: Xmm) {
        let [t, u, _] = self.vector_scratch();
        let mut known = |from: Xmm, scratch: Xmm| {
            if from.0 < 16 {
                return from;
            }
            self.asm.vector_copy(scratch, from);
            scratch
        };
        let (n, m) = (known(n, t), known(m, u));
        let (predicate, zeros_differ) = match order {
            Order::Equal => (EQUAL, false),
            Order::GreaterOrEqual => (GREATER_OR_EQUAL, false),
            Order::LessOrEqual => (LESS_OR_EQUAL, false),
            Order::Greater => (GREATER, true),
            Order::Less => (LESS, true),
        };
        let predicate = if predicate != EQUAL && self.meets_nans() {
            let [t, u, w] = self.vector_scratch();
            if self.is_again() {
                // Zeros may be in the last one.
                if m != w {
                    self.look_at_operands(shape, n, m.into());
                }
                self.tell_invalid();
            } else {
                let other = [t, u, w].into_iter().find(|&it| it != n && it != m);
                let other = other.unwrap_or(t);
                self.compare_into(shape, UNORDERED, other, n, m);
                self.again_if_any(shape, other);
            }
            predicate | PASSES
        } else {
            predicate
        };
        let clear = match shape.lanes {
            Lanes::Full => true,
            Lanes::Low => zeros_differ,
            Lanes::One => false,
        };
        let home = self.place_for(vd, clear);
        let to = if home.0 < 16 { home } else { t };
        self.compare_into(shape, predicate, to, n, m);
        self.write_lanes(vd, shape, to, clear);
    }

    // ------------------------------------------------------------------ one vector

    fn one_vector(&mut self, op: V2Op, shape: Shape, vd: V, vn: V) -> Done {
        let order = match op {
            V2Op::Fcmeq => Order::Equal,
            V2Op::Fcmge => Order::GreaterOrEqual,
            V2Op::Fcmgt => Order::Greater,
            V2Op::Fcmle => Order::LessOrEqual,
            V2Op::Fcmlt => Order::Less,
            _ => return self.one_vector_computed(op, shape, vd, vn),
        };
        let [t, _, w] = self.vector_scratch();
        let n = self.source(vn, shape, t);
        self.zero(w);
        self.write_comparison(order, shape, vd, n, w);
        Ok(())
    }

    fn one_vector_computed(&mut self, op: V2Op, shape: Shape, vd: V, vn: V) -> Done {
        match op {
            V2Op::Fabs => {
                let [t, ..] = self.vector_scratch();
                let n = self.vector_read(vn, t);
                let digits = self.lanes_of(shape, sign(shape.esz) - 1);
                let to = self.vector_dest(vd, t);
                self.asm.vector(VANDPS, to, n, digits);
                self.write_lanes(vd, shape, to, true);
            }
            V2Op::Fneg => {
                let [t, ..] = self.vector_scratch();
                let clear = self.is_clear(vn, shape);
                let n = self.source(vn, shape, t);
                let signs = self.lanes_of(shape, sign(shape.esz));
                let clear = clear || shape.lanes == Lanes::Low;
                let to = self.place_for(vd, clear);
                self.asm.vector(VXORPS, to, n, signs);
                self.write_lanes(vd, shape, to, clear);
            }
            V2Op::Fsqrt if self.meets_negatives() => self.roots_of_any(shape, vd, vn),
            V2Op::Fsqrt => {
                let [t, ..] = self.vector_scratch();
                let n = self.second(vn, shape, t);
                let to = self.place_for(vd, !self.is_checked());
                self.vector1(shape.of(SQRT), to, n);
                self.check_lanes(shape, to, false);
                self.write_lanes(vd, shape, to, true);
            }
            V2Op::Frintn => self.round_lanes(TO_EVEN | QUIET, shape, vd, vn),
            V2Op::Frintm => self.round_lanes(DOWN | QUIET, shape, vd, vn),
            V2Op::Frintp => self.round_lanes(UP | QUIET, shape, vd, vn),
            V2Op::Frintz => self.round_lanes(TO_ZERO, shape, vd, vn),
            V2Op::Frintx => self.round_lanes(AS_MXCSR, shape, vd, vn),
            V2Op::Frinti => self.round_lanes(AS_MXCSR | QUIET, shape, vd, vn),
            V2Op::Frinta => {
                let [t, _, w] = self.vector_scratch();
                let n = self.source(vn, shape, w);
                self.look_at_lanes(shape, n);
                self.round_lanes_away(shape, t, n);
                self.check_lanes(shape, t, false);
                self.write_lanes(vd, shape, t, true);
            }
            V2Op::Fcvtzs => self.lanes_to_signed(None, shape, 0, vd, vn),
            V2Op::Fcvtns => self.lanes_to_signed(Some(TO_EVEN), shape, 0, vd, vn),
            V2Op::Fcvtms => self.lanes_to_signed(Some(DOWN), shape, 0, vd, vn),
            V2Op::Fcvtps => self.lanes_to_signed(Some(UP), shape, 0, vd, vn),
            V2Op::Fcvtas => self.lanes_away_to_signed(shape, vd, vn),
            V2Op::Fcvtzu => self.vector_to_unsigned(Round::Z, shape, vd, vn),
            V2Op::Fcvtnu => self.vector_to_unsigned(Round::N, shape, vd, vn),
            V2Op::Fcvtmu => self.vector_to_unsigned(Round::M, shape, vd, vn),
            V2Op::Fcvtpu => self.vector_to_unsigned(Round::P, shape, vd, vn),
            V2Op::Fcvtau => self.vector_to_unsigned(Round::A, shape, vd, vn),
            V2Op::Scvtf => self.lanes_from_integers(true, shape, 0, vd, vn),
            V2Op::Ucvtf => self.lanes_from_integers(false, shape, 0, vd, vn),
            V2Op::Frecpe | V2Op::Frsqrte if shape.esz == Size::S => {
                self.estimate(op == V2Op::Frsqrte, shape.lanes, vd, vn);
            }
            _ if is_float(op) => self.operate(),
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    fn round_lanes(&mut self, rounding: u8, shape: Shape, vd: V, vn: V) {
        let [t, ..] = self.vector_scratch();
        let n = self.source(vn, shape, t);
        self.look_at_lanes(shape, n);
        let to = self.place_for(vd, !self.is_checked());
        self.vector1_imm(shape.of(ROUND), to, n, rounding);
        self.check_lanes(shape, to, false);
        self.write_lanes(vd, shape, to, true);
    }

    /// `t`, the first scratch register, = the integers nearest to `n`, ties away from zero: the integer
    /// part, and one more if what is left is a half or more. Overwrites the others, but reads `n`, which
    /// may be the last, before that.
    fn round_lanes_away(&mut self, shape: Shape, t: Xmm, n: Xmm) {
        // Doesn't trap for a quiet NaN.
        const GREATER_OR_EQUAL_QUIET: u8 = 0x1d;
        let [_, u, w] = self.vector_scratch();
        let digits = self.lanes_of(shape, sign(shape.esz) - 1);
        let signs = self.lanes_of(shape, sign(shape.esz));
        let half = self.lanes_of(shape, power(shape.esz, -1));
        let one = self.lanes_of(shape, power(shape.esz, 0));
        self.vector1_imm(shape.of(ROUND), t, n, TO_ZERO);
        self.asm.vector(shape.of(SUB), u, n, t);
        self.asm.vector(VANDPS, u, u, digits);
        self.compare_into(shape, GREATER_OR_EQUAL_QUIET, u, u, half);
        self.asm.vector(VANDPS, u, u, one);
        // With `n`'s sign, 0 too: so -0 stays what it is.
        self.asm.vector(VANDPS, w, n, signs);
        self.asm.vector(VORPS, u, u, w);
        self.asm.vector(shape.of(ADD), t, t, u);
    }

    // ------------------------------------------------------------------ conversions

    /// As [`Emitter::source`], with zeros above a single S too.
    pub(super) fn isolated(&mut self, register: V, shape: Shape, scratch: Xmm) -> Xmm {
        let from = self.source(register, shape, scratch);
        if shape.lanes != Lanes::One || self.is_clear(register, shape) {
            return from;
        }
        self.asm.vector_imm(VINSERTPS, scratch, from, from, 0b1110);
        scratch
    }

    /// The register = `rax`, and `high` above it.
    pub(super) fn write_general_lanes(&mut self, vd: V, high: Option<crate::asm::Gpr>) {
        let [t, ..] = self.vector_scratch();
        self.asm.low_from(t, RAX);
        if let Some(high) = high {
            self.asm.insert_high(t, high);
            return self.vector_write(vd, t);
        }
        self.vector_write_low(vd, Size::D, t);
    }

    /// The lanes times 2 to the power of `fbits`, in `scratch` if that isn't 0. Nothing is lost, and what is out of any integer's reach
    /// stays so: a product too large would tell of that. `signed`: there may be numbers with a sign.
    fn scaled(&mut self, shape: Shape, fbits: u8, signed: bool, n: Xmm, scratch: Xmm) -> Xmm {
        if fbits == 0 {
            return n;
        }
        let last = if shape.esz == Size::D { 1023 } else { 127 } - i32::from(fbits);
        let most = power(shape.esz, last);
        let limit = self.lanes_of(shape, most);
        self.asm.vector(shape.of(MIN), scratch, n, limit);
        if signed {
            let limit = self.lanes_of(shape, most | sign(shape.esz));
            self.asm.vector(shape.of(MAX), scratch, scratch, limit);
        }
        let scale = self.lanes_of(shape, power(shape.esz, fbits.into()));
        self.asm.vector(shape.of(MUL), scratch, scratch, scale);
        scratch
    }

    /// To zero, or first rounded to an integer.
    fn lanes_to_signed(&mut self, rounding: Option<u8>, shape: Shape, fbits: u8, vd: V, vn: V) {
        if fbits == 0 && self.meets_nans() {
            if shape.esz == Size::S {
                return self.lanes_to_nearest(rounding, shape, vd, vn);
            }
            if shape.lanes == Lanes::One {
                return self.double_to_nearest(rounding, shape, vd, vn);
            }
        }
        let [t, ..] = self.vector_scratch();
        let n = match shape.esz {
            Size::S => self.isolated(vn, shape, t),
            _ => self.source(vn, shape, t),
        };
        self.look_at_lanes(shape, n);
        let n = self.scaled(shape, fbits, true, n, t);
        self.convert_lanes(rounding, shape, vd, n);
    }

    /// The same of numbers that are in reach, which are zero above the lanes if they are of S.
    pub(super) fn convert_lanes(&mut self, rounding: Option<u8>, shape: Shape, vd: V, mut n: Xmm) {
        let [t, ..] = self.vector_scratch();
        if let Some(rounding) = rounding {
            // All lanes of S, as the conversion below reads them.
            let op = shape.packed(VROUNDPS, shape.of(ROUND));
            self.vector1_imm(op, t, n, rounding);
            n = t;
        }
        if shape.esz == Size::S {
            let to = self.vector_dest(vd, t);
            self.vector1(VCVTTPS2DQ, to, n);
            return self.write_lanes(vd, shape, to, true);
        }
        self.cut_doubles(shape, vd, n);
    }

    /// FCVTAS. The conversion before the rounding tells of what is lost, and traps for what is out of reach.
    fn lanes_away_to_signed(&mut self, shape: Shape, vd: V, vn: V) {
        let [t, u, w] = self.vector_scratch();
        if shape.esz == Size::S {
            let n = self.isolated(vn, shape, w);
            self.look_at_lanes(shape, n);
            self.vector1(VCVTTPS2DQ, u, n);
            self.round_lanes_away(shape.packed_low(), t, n);
            let to = self.vector_dest(vd, t);
            self.vector1(VCVTTPS2DQ, to, t);
            return self.write_lanes(vd, shape, to, true);
        }
        let n = self.source(vn, shape, w);
        self.look_at_lanes(shape, n);
        if self.avx512() && shape.lanes == Lanes::Full {
            self.vector1(VCVTTPD2QQ, u, n);
        } else {
            self.cut_to_general(shape, n);
        }
        self.round_lanes_away(shape, t, n);
        self.cut_doubles(shape, vd, t);
    }

    /// The register = the integer parts of doubles.
    fn cut_doubles(&mut self, shape: Shape, vd: V, n: Xmm) {
        let [t, ..] = self.vector_scratch();
        if self.avx512() && shape.lanes == Lanes::Full {
            let to = self.vector_dest(vd, t);
            self.vector1(VCVTTPD2QQ, to, n);
            return self.vector_write(vd, to);
        }
        let high = self.cut_to_general(shape, n);
        self.write_general_lanes(vd, high);
    }

    /// `rax` = the integer part of the first lane, and another register that of the second, if there is one.
    fn cut_to_general(&mut self, shape: Shape, n: Xmm) -> Option<crate::asm::Gpr> {
        let [_, u, _] = self.vector_scratch();
        self.cut(Size::D, Width::B64, RAX, n);
        if shape.lanes != Lanes::Full {
            return None;
        }
        self.asm.vector(VUNPCKHPD, u, n, n);
        self.cut(Size::D, Width::B64, RCX, u);
        Some(RCX)
    }

    fn vector_to_unsigned(&mut self, round: Round, shape: Shape, vd: V, vn: V) {
        if shape.esz == Size::S {
            self.lanes_to_unsigned(round, shape, 0, vd, vn);
        } else {
            self.doubles_to_unsigned(round, shape, 0, vd, vn);
        }
    }

    /// To 32 bits. x86's conversion is to a signed integer: what is out of its reach is left to the runtime above, and done here
    /// below, where programs count on getting 0. That is off the main way, as is any number with a sign.
    fn lanes_to_unsigned(&mut self, round: Round, shape: Shape, fbits: u8, vd: V, vn: V) {
        let [t, u, w] = self.vector_scratch();
        let mut n = self.isolated(vn, shape, w);
        let packed = shape.packed_low();
        let sign = sign(Size::S);
        // The instructions that look at signs know 16 registers.
        if n.0 >= 16 {
            self.asm.vector_copy(w, n);
            n = w;
        }
        if self.is_again() {
            n = self.scaled(shape, fbits, true, n, w);
            // Those that would be rounded to less than 0.
            let (predicate, limit) = match round {
                Round::Z | Round::P => (LESS_OR_EQUAL, power(Size::S, 0) | sign),
                Round::N => (LESS, power(Size::S, -1) | sign),
                Round::A => (LESS_OR_EQUAL, power(Size::S, -1) | sign),
                Round::M => (LESS, 0),
            };
            let limit = self.asm.constant(splat(Size::S, limit));
            self.compare_into(packed, predicate, u, n, limit);
            self.asm.general_from(VMOVMSKPS, Width::B32, RAX, u);
            self.asm.vector(VANDNPS, w, u, n);
            n = w;
        } else {
            self.look_at_lanes(packed, n);
            self.asm.general_from(VMOVMSKPS, Width::B32, RAX, n);
            self.asm.test(Width::B32, RAX, RAX);
            self.again_if(Cc::Ne);
            n = self.scaled(shape, fbits, false, n, w);
        }
        let rounding = match round {
            Round::Z => None,
            Round::N => Some(TO_EVEN),
            Round::P => Some(UP),
            Round::M => Some(DOWN),
            Round::A => {
                // Tells of what is lost.
                self.vector1(VCVTTPS2DQ, u, n);
                self.round_lanes_away(packed, t, n);
                n = t;
                None
            }
        };
        if let Some(rounding) = rounding {
            self.vector1_imm(VROUNDPS, t, n, rounding);
            n = t;
        }
        let to = self.vector_dest(vd, t);
        self.vector1(VCVTTPS2DQ, to, n);
        self.write_lanes(vd, shape, to, true);
        if self.is_again() {
            // Only now that nothing traps any more. Programs that do this do it often, and whoever only looks waits for nobody.
            self.asm.test(Width::B32, RAX, RAX);
            let none = self.asm.skip_if(Cc::E);
            let fpsr = Mem::state(core::mem::offset_of!(state::Cpu, fpsr));
            self.asm.test_imm(Width::B32, fpsr, 1);
            let told = self.asm.skip_if(Cc::Ne);
            self.asm.alu_imm(Width::B32, Alu::Or, fpsr, 1);
            self.asm.land(told);
            self.asm.land(none);
        }
    }

    /// To 64 bits, one after the other.
    fn doubles_to_unsigned(&mut self, round: Round, shape: Shape, fbits: u8, vd: V, vn: V) {
        let [t, _, w] = self.vector_scratch();
        let n = self.source(vn, shape, w);
        self.look_at_lanes(shape, n);
        let n = self.scaled(shape, fbits, true, n, w);
        if shape.lanes == Lanes::One {
            self.unsigned_to_general(true, round, Size::D, (Size::D, n), RAX, Emitter::rare_if);
            return self.write_general_lanes(vd, None);
        }
        self.unsigned_to_general(true, round, Size::D, (Size::D, n), RDX, Emitter::rare_if);
        self.asm.vector(VUNPCKHPD, w, n, n);
        self.unsigned_to_general(true, round, Size::D, (Size::D, w), RAX, Emitter::rare_if);
        self.asm.low_from(t, RDX);
        self.asm.insert_high(t, RAX);
        self.vector_write(vd, t);
    }

    fn lanes_from_integers(&mut self, signed: bool, shape: Shape, fbits: u8, vd: V, vn: V) {
        let [t, u, w] = self.vector_scratch();
        let scaled = fbits != 0;
        let to = self.place_for(vd, !scaled);
        match (shape.esz, shape.lanes) {
            (Size::S, _) if signed => {
                let n = self.isolated(vn, shape, t);
                self.vector1(VCVTDQ2PS, to, n);
            }
            (Size::S, Lanes::Full | Lanes::Low) => {
                let n = self.source(vn, shape, t);
                if self.avx512() {
                    self.vector1(VCVTUDQ2PS, to, n);
                } else {
                    // Halves of 16 bits are exact, so there is one rounding.
                    let low = self.asm.constant(splat(Size::S, 0xffff));
                    let scale = self.asm.constant(splat(Size::S, power(Size::S, 16)));
                    self.asm.vector(VPAND, u, n, low);
                    self.vector_shift(SRLD, w, n, 16);
                    self.vector1(VCVTDQ2PS, u, u);
                    self.vector1(VCVTDQ2PS, w, w);
                    self.asm.vector(VMULPS, w, w, scale);
                    self.asm.vector(VADDPS, to, w, u);
                }
            }
            (_, Lanes::Full) if self.avx512() => {
                let op = if signed { VCVTQQ2PD } else { VCVTUQQ2PD };
                let n = self.vector_operand(vn);
                self.vector1(op, to, n);
            }
            (_, Lanes::Full) if signed => {
                let n = self.vector_read(vn, t);
                self.asm.low_half(RAX, n);
                self.asm.high_half(RCX, n);
                self.zero(w);
                self.asm.vector_from(VCVTSI2SD, Width::B64, t, w, RAX);
                self.asm.vector_from(VCVTSI2SD, Width::B64, u, w, RCX);
                self.asm.vector(VUNPCKLPD, to, t, u);
            }
            (_, Lanes::Full) => {
                let n = self.vector_read(vn, t);
                // The halves as the last bits of 2^52 and of 2^84. Taking those away again is exact but
                // for the last sum, and no result is a negative zero.
                let low = self.asm.constant(splat(Size::D, 0xffff_ffff));
                let first = self.asm.constant(splat(Size::D, power(Size::D, 52)));
                let second = self.asm.constant(splat(Size::D, power(Size::D, 84)));
                let both = power(Size::D, 84) | 1 << 20;
                let both = self.asm.constant(splat(Size::D, both));
                let digits = self.asm.constant(splat(Size::D, sign(Size::D) - 1));
                self.asm.vector(VPAND, u, n, low);
                self.vector_shift(SRLQ, w, n, 32);
                self.asm.vector(VPOR, u, u, first);
                self.asm.vector(VPOR, w, w, second);
                self.asm.vector(VSUBPD, w, w, both);
                self.asm.vector(VADDPD, w, w, u);
                self.asm.vector(VANDPS, to, w, digits);
            }
            (esz, _) => {
                // One lane, through a general register.
                let sf = esz == Size::D;
                self.zero(w);
                match self.vector_home(vn) {
                    None if signed => {
                        let slot = Rm::Mem(Self::vector_slot(vn));
                        self.signed_from_general(sf, esz, to, slot);
                    }
                    home => {
                        match home {
                            None => self.asm.mov(width(sf), RAX, Self::vector_slot(vn)),
                            Some(home) => {
                                self.asm.general_from_reg(VMOVD_STORE, width(sf), RAX, home);
                            }
                        }
                        if signed {
                            self.signed_from_general(sf, esz, to, RAX.into());
                        } else {
                            self.unsigned_from_general(sf, esz, to, RAX, Reg::ZR);
                        }
                    }
                }
            }
        }
        if scaled {
            let scale = self.lanes_of(shape, power(shape.esz, -i32::from(fbits)));
            let last = self.vector_dest(vd, t);
            self.asm.vector(shape.of(MUL), last, to, scale);
            return self.write_lanes(vd, shape, last, true);
        }
        self.write_lanes(vd, shape, to, true);
    }

    /// FCVTL: the lower half, or the upper with `q`, to lanes twice as wide.
    fn lengthen_floats(&mut self, esz: Size, q: bool, vd: V, vn: V) {
        let [t, ..] = self.vector_scratch();
        if esz == Size::H && self.ctx.has(Ctx::FP_HALF) {
            return self.operate();
        }
        let from = match self.vector_part(vn, if q { 8 } else { 0 }) {
            Some(slot) => Vm::Mem(slot),
            None if q => {
                let n = self.vector_read(vn, t);
                self.asm.vector(VUNPCKHPD, t, n, n);
                t.into()
            }
            None => self.vector_operand(vn),
        };
        let shape = Shape {
            lanes: Lanes::Full,
            esz: if esz == Size::H { Size::S } else { Size::D },
        };
        let to = self.place_for(vd, !self.is_checked());
        self.vector1(shape.packed(VCVTPH2PS, VCVTPS2PD), to, from);
        self.check_lanes(shape, to, false);
        self.write_lanes(vd, shape, to, true);
    }

    /// FCVTN: to lanes half as wide, in the lower half, or with `high` in the upper one of a register
    /// whose lower one stays.
    fn shorten_floats(&mut self, esz: Size, high: bool, vd: V, vn: V) {
        let [t, u, _] = self.vector_scratch();
        let shape = |lanes, esz| Shape { lanes, esz };
        let to = self.place_for(vd, !high && !self.is_checked());
        if esz == Size::H {
            if self.ctx.has(Ctx::FP_HALF) {
                return self.operate();
            }
            let mut n = self.vector_read(vn, t);
            if self.one_nan() {
                self.asm.vector_copy(t, n);
                n = t;
                self.check_lanes(shape(Lanes::Full, Size::S), n, false);
            }
            self.asm.vector_into(VCVTPS2PH, to, n, Some(AS_MXCSR));
            if self.flushes() {
                // The least normal half may be one that was rounded up to it, and ARM looks before that. As beside a NaN, another
                // lane's trap would tell of it.
                let least = self.asm.constant(splat(Size::H, 0x0400 << 1));
                self.asm.vector(VPADDW, u, to, to);
                self.asm.vector(VPCMPEQW, u, u, least);
                self.asm.general_from(VPMOVMSKB, Width::B32, RAX, u);
                self.asm.test(Width::B32, RAX, RAX);
                self.rare_if(Cc::Ne);
            }
        } else {
            let n = self.vector_operand(vn);
            self.vector1(VCVTPD2PS, to, n);
            self.check_lanes(shape(Lanes::Low, Size::S), to, true);
        }
        if high {
            let old = self.vector_read(vd, u);
            let to = self.vector_dest(vd, t);
            self.asm.vector(VUNPCKLPD, to, old, t);
            return self.vector_write(vd, to);
        }
        self.vector_write_low(vd, Size::D, to);
    }
}

/// The exponent of the least normal number.
pub(super) const fn least(esz: Size) -> i32 {
    match esz {
        Size::D => -1022,
        _ => -126,
    }
}

const fn one_and_a_half(esz: Size) -> u64 {
    match esz {
        Size::D => power(esz, 0) | 1 << 51,
        _ => power(esz, 0) | 1 << 22,
    }
}

impl Shape {
    /// The same with instructions for all lanes, for one that has zeros above.
    pub(super) const fn packed_low(self) -> Shape {
        match self.lanes {
            Lanes::One => Shape {
                lanes: Lanes::Low,
                ..self
            },
            _ => self,
        }
    }
}

/// Whether the operation is one on floating-point numbers, or an estimate of one.
const fn is_float(op: V2Op) -> bool {
    use V2Op::*;
    matches!(
        op,
        Fcmgt
            | Fcmge
            | Fcmeq
            | Fcmle
            | Fcmlt
            | Fabs
            | Fneg
            | Fsqrt
            | Frintn
            | Frintm
            | Frintp
            | Frintz
            | Frinta
            | Frintx
            | Frinti
            | Frint32z
            | Frint32x
            | Frint64z
            | Frint64x
            | Fcvtns
            | Fcvtnu
            | Fcvtms
            | Fcvtmu
            | Fcvtps
            | Fcvtpu
            | Fcvtzs
            | Fcvtzu
            | Fcvtas
            | Fcvtau
            | Scvtf
            | Ucvtf
            | Urecpe
            | Ursqrte
            | Frecpe
            | Frsqrte
            | Frecpx
    )
}
