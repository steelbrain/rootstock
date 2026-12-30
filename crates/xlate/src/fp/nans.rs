//! Instructions that have often met a NaN, or a number that no integer is near enough to.
//!
//! In a comparison, an extreme, a product with an addend and a conversion x86 calls a quiet NaN invalid, or takes another one than ARM.
//! So the ordinary code raises an exception for one, and the runtime does the instruction (docs/interfaces.md, section 6). That costs
//! nothing where there is none, and most programs have none. Some have them at one place all the time: `undefined < 1` in JavaScript, or
//! the state of a filter that has met one once. An instruction that has raised 100 exceptions ([`learns`](super::learns)) gets the code
//! here. It looks for such numbers by comparisons that a quiet NaN passes, and sees to them off the main way.
//!
//! A signaling NaN raises an exception in these comparisons too, before anything has changed. So every NaN from there on is a quiet one, and
//! ARM's result, if it is a NaN, is one of the operands as it is.

use a64::{Fp3Op, Lanes, Size, V};

use super::lanes::{
    EQUAL, Float, GREATER_OR_EQUAL, MADD, MAX, MIN, MSUB, NMADD, NMSUB, NOT_LESS, ORDERED, Shape,
    UNORDERED,
};
use super::power;
use crate::asm::{Alu, Cc, Gpr, RAX, RCX, RDX, Vm, Width, Xmm};
use crate::emit::Emitter;
use crate::vector::{SRLD, sign, splat};
use crate::vop::*;

/// Added to a predicate of `VCMPPS` that a quiet NaN doesn't pass, it does.
pub(super) const PASSES: u8 = 0x10;

/// The last factor of a product: a register, or one lane of it for all of the first.
#[derive(Clone, Copy)]
pub(super) struct Factor {
    pub(super) from: V,
    pub(super) lane: Option<u8>,
}

impl Emitter<'_> {
    /// Whether this instruction gets the code here. If FPCR isn't in its default state the runtime does each NaN as before.
    pub(super) fn meets_nans(&self) -> bool {
        self.has_met(self.word()) && !self.is_checked() && !self.is_alternate()
    }

    /// The register, or a copy in `scratch` if it is one that comparisons don't know: they know 16.
    pub(super) fn known(&mut self, from: Xmm, scratch: Xmm) -> Xmm {
        if from.0 < 16 {
            return from;
        }
        self.asm.vector_copy(scratch, from);
        scratch
    }

    /// A copy of the lanes of a register.
    fn copy_of(&mut self, register: V, shape: Shape, to: Xmm) {
        let from = self.source(register, shape, to);
        self.asm.vector_copy(to, from);
    }

    /// Does the instruction again, off the main way, if any lane of `mask` is set.
    pub(super) fn again_if_any(&mut self, shape: Shape, mask: Xmm) {
        self.lanes_to_general(shape, RAX, mask);
        self.asm.test(Width::B32, RAX, RAX);
        self.again_if(Cc::Ne);
    }

    /// `to` = a bit for each lane of `mask`.
    fn lanes_to_general(&mut self, shape: Shape, to: Gpr, mask: Xmm) {
        let op = shape.packed(VMOVMSKPS, VMOVMSKPD);
        self.asm.general_from(op, Width::B32, to, mask);
        if shape.lanes == Lanes::One {
            self.asm.alu_imm(Width::B32, Alu::And, to, 1);
        }
    }

    /// `to` = the lanes of `from` that are a NaN, and its own elsewhere. `from` is a scratch register and is lost, as is `mask`.
    fn take_nans(&mut self, shape: Shape, to: Xmm, from: Xmm, mask: Xmm) {
        self.compare_into(shape, UNORDERED, mask, from, from);
        self.asm.vector(VPANDN, to, mask, to);
        self.asm.vector(VPAND, from, from, mask);
        self.asm.vector(VPOR, to, to, from);
    }

    /// FMAX, FMIN, and FMAXNM and FMINNM, `to_numbers`, for which a number is more than a NaN.
    pub(super) fn extremes_and_nans(
        &mut self,
        largest: bool,
        to_numbers: bool,
        shape: Shape,
        vd: V,
        [vn, vm]: [V; 2],
    ) {
        let [t, u, w] = self.vector_scratch();
        let n = self.source(vn, shape, t);
        let mut n = self.known(n, t);
        let m = self.source(vm, shape, u);
        let mut m = self.known(m, u);
        if !self.is_again() {
            self.compare_into(shape, UNORDERED, w, n, m);
            self.again_if_any(shape, w);
            return self.write_extremes(largest, shape, vd, [vn, vm], [n, m]);
        }
        if to_numbers {
            // Where one is a NaN, the other twice.
            self.compare_into(shape, UNORDERED, w, n, n);
            self.asm.vector(VPANDN, t, w, n);
            self.asm.vector(VPAND, w, w, m);
            self.asm.vector(VPOR, t, t, w);
            self.compare_into(shape, UNORDERED, w, m, m);
            self.asm.vector(VPANDN, u, w, m);
            let other = self.vector_operand(vn);
            self.asm.vector(VPAND, w, w, other);
            self.asm.vector(VPOR, u, u, w);
            (n, m) = (t, u);
        }
        // Zeros where a NaN is left, and it instead of them.
        self.compare_into(shape, UNORDERED, w, n, m);
        self.asm.vector(VPANDN, t, w, n);
        self.asm.vector(VPANDN, u, w, m);
        let (op, join) = if largest { (MAX, VANDPS) } else { (MIN, VORPS) };
        self.asm.vector(shape.of(op), w, t, u);
        self.asm.vector(shape.of(op), u, u, t);
        self.asm.vector(join, t, w, u);
        if to_numbers {
            // Both are one, and the first counts.
            let m = self.source(vm, shape, u);
            let m = self.known(m, u);
            self.compare_into(shape, UNORDERED, u, m, m);
            self.copy_of(vn, shape, w);
            self.asm.vector(VPAND, u, u, w);
            self.compare_into(shape, UNORDERED, w, w, w);
            self.asm.vector(VPAND, u, u, w);
            self.asm.vector(VPOR, t, t, u);
        } else {
            for from in [vm, vn] {
                self.copy_of(from, shape, u);
                self.take_nans(shape, t, u, w);
            }
        }
        self.write_lanes(vd, shape, t, shape.lanes != Lanes::One);
    }

    /// Goes to [the code below](Emitter::sum_and_nans) if a lane of the addend or of the first factor is a NaN: of the last factor alone x86 takes
    /// the same as ARM. The addend is in the first scratch register or in one that isn't one, and the factor may be in the last.
    pub(super) fn look_for_nans(&mut self, shape: Shape, addend: Xmm, n: Vm) {
        let [t, _, w] = self.vector_scratch();
        let a = self.known(addend, t);
        let n: Vm = match n {
            Vm::Reg(n) => self.known(n, w).into(),
            n => n,
        };
        self.compare_into(shape, UNORDERED, w, a, n);
        self.again_if_any(shape, w);
    }

    /// FMADD, FMLA and their kind off the main way: `op` where nothing is a NaN, and else the addend's first, then that of the first factor.
    /// `turned`: ARM changes the sign of the addend, and of the first factor, a NaN's too.
    pub(super) fn sum_and_nans(
        &mut self,
        op: Float,
        turned: [bool; 2],
        shape: Shape,
        vd: V,
        [va, vn]: [V; 2],
        m: Factor,
    ) {
        let [t, u, w] = self.vector_scratch();
        // Beside an addend that is a NaN, zero times infinity still is invalid.
        self.copy_of(va, shape, t);
        self.last_factor(shape, m);
        self.compare_into(shape, UNORDERED, w, t, t);
        self.lanes_to_general(shape, RAX, w);
        self.copy_of(vn, shape, w);
        for (to, factor) in [(RCX, w), (RDX, u)] {
            let digits = self.lanes_of(shape, sign(shape.esz) - 1);
            self.asm.vector(VPAND, w, factor, digits);
            let infinity = power(shape.esz, if shape.esz == Size::D { 1024 } else { 128 });
            let infinity = self.lanes_of(shape, infinity);
            self.compare_into(shape, EQUAL, w, w, infinity);
            self.lanes_to_general(shape, to, w);
        }
        self.asm.alu(Width::B32, Alu::Or, RCX, RDX);
        self.asm.alu(Width::B32, Alu::And, RAX, RCX);
        self.rare_if(Cc::Ne);

        // Both factors are zero where one of the three is a NaN.
        self.copy_of(vn, shape, w);
        self.compare_into(shape, UNORDERED, w, w, u);
        self.compare_into(shape, UNORDERED, t, t, t);
        self.asm.vector(VPOR, t, t, w);
        self.asm.vector(VPANDN, u, t, u);
        self.copy_of(vn, shape, w);
        self.asm.vector(VPANDN, w, t, w);
        self.copy_of(va, shape, t);
        self.asm.vector(shape.of(op), t, w, u);
        // The last one counts.
        self.last_factor(shape, m);
        self.take_nans(shape, t, u, w);
        for (from, turned) in [(vn, turned[1]), (va, turned[0])] {
            self.copy_of(from, shape, u);
            if turned {
                let signs = self.lanes_of(shape, sign(shape.esz));
                self.asm.vector(VXORPS, u, u, signs);
            }
            self.take_nans(shape, t, u, w);
        }
        self.vector_scratch_is_gone();
        // Zero less zero is -0 if it is rounded down.
        let clear = match shape.lanes {
            Lanes::Full => true,
            Lanes::Low => !turned[1],
            Lanes::One => false,
        };
        self.write_lanes(vd, shape, t, clear);
    }

    /// The second scratch register = the last factor of a product.
    fn last_factor(&mut self, shape: Shape, m: Factor) {
        let [_, u, _] = self.vector_scratch();
        self.vector_scratch_is_gone();
        let from = match m.lane {
            Some(lane) => self.element(shape, m.from, lane),
            None => self.source(m.from, shape, u),
        };
        self.asm.vector_copy(u, from);
    }

    /// FCVTZS and those that round first, to integers of 32 bits: the nearest there is for a number that is out of reach, and 0 for a NaN.
    pub(super) fn lanes_to_nearest(&mut self, rounding: Option<u8>, shape: Shape, vd: V, vn: V) {
        let [t, u, w] = self.vector_scratch();
        let n = self.isolated(vn, shape, t);
        let n = self.known(n, t);
        let packed = shape.packed_low();
        let limit = power(Size::S, 31);
        let above = self.asm.constant(splat(Size::S, limit));
        let digits = self.asm.constant(splat(Size::S, sign(Size::S) - 1));
        self.asm.vector(VPAND, w, n, digits);
        self.compare_into(packed, NOT_LESS | PASSES, w, w, above);
        if !self.is_again() {
            self.again_if_any(packed, w);
            return self.convert_lanes(rounding, shape, vd, n);
        }
        // The least integer is in reach.
        let least = limit | sign(Size::S);
        let least = self.asm.constant(splat(Size::S, least));
        self.compare_into(packed, EQUAL, u, n, least);
        self.asm.vector(VPANDN, w, u, w);
        self.lanes_to_general(packed, RAX, w);
        self.compare_into(packed, ORDERED, u, n, n);
        self.asm.vector(VPAND, u, u, n);
        if let Some(rounding) = rounding {
            self.vector1_imm(VROUNDPS, u, u, rounding);
        }
        // Ones without the first bit for those above, and zeros for the conversion.
        self.compare_into(packed, GREATER_OR_EQUAL | PASSES, w, u, above);
        self.asm.vector(VMAXPS, u, u, least);
        self.asm.vector(VPANDN, u, w, u);
        self.vector1(VCVTTPS2DQ, u, u);
        self.vector_shift(SRLD, w, w, 1);
        self.asm.vector(VPOR, u, u, w);
        self.asm.test(Width::B32, RAX, RAX);
        let in_reach = self.asm.skip_if(Cc::E);
        self.tell_invalid();
        self.asm.land(in_reach);
        self.write_lanes(vd, shape, u, true);
    }

    /// The same of one double.
    pub(super) fn double_to_nearest(&mut self, rounding: Option<u8>, shape: Shape, vd: V, vn: V) {
        let [t, ..] = self.vector_scratch();
        let mut n = self.source(vn, shape, t);
        if let Some(rounding) = rounding {
            // Those out of reach are integers.
            self.asm.vector_imm(VROUNDSD, t, n, n, rounding);
            n = t;
        }
        self.cut_or_saturate(Size::D, true, 63, RAX, n);
        self.write_general_lanes(vd, None);
    }

    /// FCMPE's flags, which may stand in EFLAGS as they come, for operands that often are a NaN: FPSR hears of it.
    pub(super) fn signal_flags(&mut self, swapped: bool, size: Size, vn: V, vm: Option<V>) {
        self.float_flags(false, swapped, size, vn, vm);
        let numbers = self.asm.skip_if(Cc::Np);
        self.tell_invalid();
        self.float_flags(false, swapped, size, vn, vm);
        self.asm.land(numbers);
    }
}

/// What [`Emitter::sum_and_nans`] takes for these.
pub(super) fn of_scalars(op: Fp3Op) -> (Float, [bool; 2]) {
    match op {
        Fp3Op::Madd => (MADD, [false, false]),
        Fp3Op::Msub => (NMADD, [false, true]),
        Fp3Op::Nmadd => (NMSUB, [true, true]),
        Fp3Op::Nmsub => (MSUB, [true, false]),
    }
}
