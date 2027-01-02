//! Instructions that have often met a NaN, or a number that no integer is near enough to.
//!
//! In a comparison, an extreme, a product with an addend and a conversion x86 calls a quiet NaN invalid, or takes another one than ARM. And where
//! an operation makes one, of infinity less infinity or of zero times infinity, it is x86's own.
//! So the ordinary code raises an exception for one, and the runtime does the instruction (docs/interfaces/host.md, section 6). That costs
//! nothing where there is none, and most programs have none. Some have them at one place all the time: `undefined < 1` in JavaScript, or
//! the state of a filter that has met one once. An instruction that has raised 100 exceptions ([`learns`](super::learns)) gets the code
//! here. It looks for such numbers by comparisons that a quiet NaN passes, and sees to them off the main way.
//!
//! With FPCR.DN set only one NaN may come out, and x86 gives any. There a result that is one has the instruction done once more off the main way,
//! from the start on, which ends with [`Emitter::settle_nans`].
//!
//! A signaling NaN raises an exception in these comparisons too, before anything has changed. So every NaN from there on is a quiet one, and
//! ARM's result, if it is a NaN, is one of the operands as it is.

use a64::{Fp3Op, Lanes, Size, V};

use super::lanes::{
    EQUAL, Float, GREATER_OR_EQUAL, MADD, MAX, MIN, MSUB, NMADD, NMSUB, NOT_LESS, ORDERED, Shape,
    UNORDERED, least,
};
use super::power;
use crate::asm::{Alu, Cc, Gpr, Mem, RAX, RCX, RDX, Vm, Width, Xmm};
use crate::emit::Emitter;
use crate::vector::{SRLD, number_bits, sign, splat};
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
    /// Whether this instruction gets the code here.
    pub(super) fn meets_nans(&self) -> bool {
        self.has_met(self.word())
    }

    /// The NaN that ARM makes itself, in each lane.
    fn made_nan(&mut self, shape: Shape) -> Vm {
        // All of the exponent, and the first digit.
        let digits = if shape.esz == Size::S { 22 } else { 51 };
        self.lanes_of(shape, sign(shape.esz) - (1 << digits))
    }

    /// The end of what is done again: with FPCR.DN each NaN of `value`, a scratch register, becomes the only one there is. `tiny`: with FPCR.FZ
    /// a result that may have been rounded up to the smallest normal number goes to the runtime. Overwrites the last two scratch registers.
    pub(super) fn settle_nans(&mut self, shape: Shape, value: Xmm, tiny: bool) {
        let [_, u, _] = self.vector_scratch();
        if self.one_nan() {
            self.compare_into(shape, UNORDERED, u, value, value);
            self.asm.vector(VPANDN, value, u, value);
            let nan = self.made_nan(shape);
            self.asm.vector(VPAND, u, u, nan);
            self.asm.vector(VPOR, value, value, u);
        }
        if tiny && self.flushes() {
            let digits = self.lanes_of(shape, sign(shape.esz) - 1);
            // In all lanes, or the zeros of those that don't count would be the same.
            let smallest = splat(shape.esz, power(shape.esz, least(shape.esz)));
            let smallest = self.asm.constant(smallest);
            self.asm.vector(VPAND, u, value, digits);
            self.compare_into(shape, EQUAL, u, u, smallest);
            self.lanes_to_general(shape, RAX, u);
            self.asm.test(Width::B32, RAX, RAX);
            // What it has written until now are scratch words, and FPSR's bit for what is invalid, which comes again.
            self.rare_if_put_back(Cc::Ne);
        }
    }

    /// Infinity in all lanes, also those that don't count: there it is not the same as the zeros that a magnitude has.
    fn infinity(&mut self, shape: Shape) -> Vm {
        self.asm.constant(splat(shape.esz, infinity(shape.esz)))
    }

    /// `to` = a bit for each lane of `from` that is infinite or a NaN. Overwrites the last scratch register.
    fn without_end(&mut self, shape: Shape, to: Gpr, from: Vm) {
        let [_, _, w] = self.vector_scratch();
        let digits = self.lanes_of(shape, sign(shape.esz) - 1);
        let infinity = self.infinity(shape);
        self.vector1(VMOVAPS, w, from);
        self.asm.vector(VPAND, w, w, digits);
        self.compare_into(shape, NOT_LESS | PASSES, w, w, infinity);
        self.lanes_to_general(shape, to, w);
    }

    /// Goes to [the code below](Emitter::calculate_any) before a sum, difference, product or quotient that may be invalid: no operand of such
    /// a sum is finite, nor both factors, and the divisor is zero or infinite. `n` and `m` are not in the last scratch register, which this
    /// overwrites.
    pub(super) fn look_for_invalid(&mut self, op: Float, shape: Shape, n: Xmm, m: Vm) {
        let [_, _, w] = self.vector_scratch();
        match op.all[0] {
            VMULPS => {
                self.without_end(shape, RAX, n.into());
                self.without_end(shape, RCX, m);
            }
            VDIVPS => {
                self.without_end(shape, RAX, m);
                self.vector1(VMOVAPS, w, m);
                let zero = self.asm.constant(0);
                self.compare_into(shape, EQUAL, w, w, zero);
                self.lanes_to_general(shape, RCX, w);
            }
            _ => {
                self.without_end(shape, RAX, n.into());
                self.asm.test(Width::B32, RAX, RAX);
                return self.again_if(Cc::Ne);
            }
        }
        self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
        self.again_if(Cc::Ne);
    }

    /// The first scratch register = `op` of any two numbers, which may be in the first two. What is invalid is told of and becomes the NaN that
    /// ARM makes. Of two NaNs x86 takes the first, as ARM does. Overwrites all scratch registers. Above a single lane there is anything.
    pub(super) fn calculate_any(&mut self, op: Float, shape: Shape, n: Xmm, m: Vm) {
        let [t, u, w] = self.vector_scratch();
        let [first, second, invalid] = [0, 1, 2].map(Self::waiting);
        self.asm.vector_store_all(first, n);
        self.vector1(VMOVAPS, u, m);
        self.asm.vector_store_all(second, u);
        let digits = self.lanes_of(shape, sign(shape.esz) - 1);
        let infinity = self.infinity(shape);
        let zero = self.asm.constant(0);
        // `t` = the lanes in which it is.
        match op.all[0] {
            VMULPS => {
                for (none, all) in [(first, second), (second, first)] {
                    self.asm.vector_load_all(t, none);
                    self.compare_into(shape, EQUAL, t, t, zero);
                    self.asm.vector_load_all(u, all);
                    self.asm.vector(VPAND, u, u, digits);
                    self.compare_into(shape, EQUAL, u, u, infinity);
                    self.asm.vector(VPAND, t, t, u);
                    if none == first {
                        self.asm.vector_store_all(invalid, t);
                    }
                }
                self.asm.vector(VPOR, t, t, invalid);
            }
            VDIVPS => {
                self.asm.vector_load_all(t, first);
                self.asm.vector(VPOR, w, t, u);
                self.asm.vector(VPAND, w, w, digits);
                self.compare_into(shape, EQUAL, w, w, zero);
                self.asm.vector(VPAND, t, t, digits);
                self.compare_into(shape, EQUAL, t, t, infinity);
                self.asm.vector(VPAND, u, u, digits);
                self.compare_into(shape, EQUAL, u, u, infinity);
                self.asm.vector(VPAND, t, t, u);
                self.asm.vector(VPOR, t, t, w);
            }
            its => {
                if its == VADDPS {
                    let signs = self.lanes_of(shape, sign(shape.esz));
                    self.asm.vector(VPXOR, u, u, signs);
                }
                self.asm.vector_load_all(t, first);
                self.compare_into(shape, EQUAL, u, t, u);
                self.asm.vector(VPAND, t, t, digits);
                self.compare_into(shape, EQUAL, t, t, infinity);
                self.asm.vector(VPAND, t, t, u);
            }
        }
        self.asm.vector_store_all(invalid, t);
        self.lanes_to_general(shape, RAX, t);
        // Zeros there, over one.
        self.asm.vector(VPANDN, w, t, first);
        self.asm.vector(VPANDN, u, t, second);
        if op.all[0] == VDIVPS {
            let one = self.lanes_of(shape, power(shape.esz, 0));
            self.asm.vector(VPAND, t, t, one);
            self.asm.vector(VPOR, u, u, t);
            if self.flushes() {
                self.quotient_by_zero(shape, second);
            }
        }
        self.asm.vector(shape.of(op), w, w, u);
        self.asm.vector_load_all(u, invalid);
        self.asm.vector(VPANDN, t, u, w);
        let nan = self.made_nan(shape);
        self.asm.vector(VPAND, u, u, nan);
        self.asm.vector(VPOR, t, t, u);
        self.asm.test(Width::B32, RAX, RAX);
        let valid = self.asm.skip_if(Cc::E);
        self.tell_invalid();
        self.asm.land(valid);
    }

    /// With FPCR.FZ set a division by zero may trap too, until FPSR has told of a denormal operand. So the dividend, in the last scratch register,
    /// becomes infinite over a divisor that is zero, in the second: that has the same quotient. `kept`: scratch words. Overwrites the first
    /// scratch register.
    fn quotient_by_zero(&mut self, shape: Shape, kept: Mem) {
        /// FPSR's bit for it.
        const BY_ZERO: i32 = 1 << 1;
        let [t, u, w] = self.vector_scratch();
        let digits = self.lanes_of(shape, sign(shape.esz) - 1);
        let infinity = self.infinity(shape);
        let zero = self.asm.constant(0);
        self.asm.vector_store_all(kept, u);
        self.compare_into(shape, EQUAL, t, u, zero);
        self.compare_into(shape, ORDERED, u, w, w);
        self.asm.vector(VPAND, t, t, u);
        // Infinity by zero is no division by zero.
        self.asm.vector(VPAND, u, w, digits);
        self.compare_into(shape, EQUAL, u, u, infinity);
        self.asm.vector(VPANDN, u, u, t);
        self.lanes_to_general(shape, RDX, u);
        self.asm.vector(VPAND, u, t, infinity);
        self.asm.vector(VPAND, t, t, digits);
        self.asm.vector(VPANDN, w, t, w);
        self.asm.vector(VPOR, w, w, u);
        self.asm.vector_load_all(u, kept);
        self.asm.test(Width::B32, RDX, RDX);
        let none = self.asm.skip_if(Cc::E);
        let fpsr = Mem::state(core::mem::offset_of!(state::Cpu, fpsr));
        self.asm.alu_imm(Width::B32, Alu::Or, fpsr, BY_ZERO);
        self.asm.land(none);
    }

    /// The operands of FRECPS and FRSQRTS, from the last scratch register and the second or from their homes, as numbers: a NaN traps. Where that
    /// was often so they are zeros there, and [`Emitter::nans_of_step`] is to come. The second result: whether the step's is known to be a number.
    /// Overwrites the first scratch register.
    pub(super) fn step_of_numbers(
        &mut self,
        shape: Shape,
        [(vn, n), (vm, m)]: [(V, Xmm); 2],
    ) -> ([Xmm; 2], bool) {
        let [t, u, w] = self.vector_scratch();
        let bits = number_bits(shape.lanes, shape.esz);
        if !self.has_met(self.word())
            || self.vector_has_numbers(vn, bits) && self.vector_has_numbers(vm, bits)
        {
            return ([n, m], self.trap_unknown_nans(shape, t, [(vn, n), (vm, m)]));
        }
        let (n, m) = (self.known(n, w), self.known(m, u));
        if self.is_again() && self.flushes() {
            for operand in [n, m] {
                self.compare_into(shape, EQUAL, t, operand, operand);
            }
        }
        self.compare_into(shape, UNORDERED, t, n, m);
        if !self.is_again() {
            self.again_if_any(shape, t);
            return ([n, m], false);
        }
        self.asm.vector(VPANDN, w, t, n);
        self.asm.vector(VPANDN, u, t, m);
        ([w, u], false)
    }

    /// The first scratch register = the NaNs of such a step where there was one, and its own elsewhere. ARM changes the sign of the first operand,
    /// a NaN's too.
    pub(super) fn nans_of_step(&mut self, shape: Shape, [vn, vm]: [V; 2]) {
        if !self.is_again() {
            return;
        }
        let [t, u, w] = self.vector_scratch();
        for (from, turned) in [(vm, false), (vn, true)] {
            self.copy_of(from, shape, u);
            if turned {
                let signs = self.lanes_of(shape, sign(shape.esz));
                self.asm.vector(VXORPS, u, u, signs);
            }
            self.take_nans(shape, t, u, w);
        }
        self.settle_nans(shape, t, false);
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
    pub(super) fn lanes_to_general(&mut self, shape: Shape, to: Gpr, mask: Xmm) {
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
        self.look_at_operands(shape, n, m.into());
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
        self.settle_nans(shape, t, false);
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
        self.look_at_operands(shape, t, u.into());
        self.compare_into(shape, UNORDERED, w, t, t);
        self.lanes_to_general(shape, RAX, w);
        self.copy_of(vn, shape, w);
        if self.flushes() {
            self.compare_into(shape, EQUAL, w, w, w);
            self.copy_of(vn, shape, w);
        }
        for (to, factor) in [(RCX, w), (RDX, u)] {
            let digits = self.lanes_of(shape, sign(shape.esz) - 1);
            self.asm.vector(VPAND, w, factor, digits);
            let infinity = self.infinity(shape);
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
        self.settle_nans(shape, t, true);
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
        self.look_at_lanes(shape, n);
        if let Some(rounding) = rounding {
            // Those out of reach are integers.
            self.asm.vector_imm(VROUNDSD, t, n, n, rounding);
            n = t;
        }
        self.cut_or_saturate(Size::D, true, 63, RAX, [n, n]);
        self.write_general_lanes(vd, None);
    }

    /// FCMPE's flags, which may stand in EFLAGS as they come, for operands that often are a NaN: FPSR hears of it.
    pub(super) fn signal_flags(&mut self, swapped: bool, size: Size, vn: V, vm: Option<V>) {
        self.float_flags(false, swapped, size, vn, vm);
        let numbers = self.asm.skip_if(Cc::Np);
        if self.flushes() {
            // Beside a NaN x86 says nothing of a denormal operand.
            let [t, u, _] = self.vector_scratch();
            for (operand, scratch) in [(Some(vn), t), (vm, u)] {
                if let Some(operand) = operand {
                    let operand = self.vector_read_low(operand, size, scratch);
                    self.look_at(size, operand);
                }
            }
        }
        self.tell_invalid();
        // It has compared them already, and nothing was raised.
        self.asm.raises_none(true);
        self.float_flags(false, swapped, size, vn, vm);
        self.asm.raises_none(false);
        self.asm.land(numbers);
    }
}

pub(super) const fn infinity(size: Size) -> u64 {
    power(size, if matches!(size, Size::D) { 1024 } else { 128 })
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
