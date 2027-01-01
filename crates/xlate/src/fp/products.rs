//! 16-bit numbers with the exponent of 32-bit ones, which are the upper halves of these: sums of products, and
//! 32-bit ones made shorter.
//!
//! BFMLALB and BFMLALT are as FMLA is. BFDOT and BFMMLA round every sum to odd: towards zero, and then the last
//! bit is set if anything was lost. x86 has no such rounding, and its own instructions for this format round to
//! even. But the difference of a rounded sum and one of its terms is the other term exactly where nothing was
//! lost, whichever of the two is larger.
//!
//! They also have a mode of their own, with denormal numbers as zeros, and tell nothing in FPSR. So the code
//! here works with another MXCSR, and puts the old one back. The runtime gets what overflows, and NaNs.
//!
//! BFCVT and BFCVTN round as FPCR says, and tell what they lose. The nearest number is a sum of integers. The
//! runtime gets the other ways to round, and all that is not zero or an ordinary number before and after.

use core::mem::offset_of;

use a64::{Inst, Lanes, Size, V, V3Op, VNarrowOp};
use state::Cpu;

use crate::asm::{Alu, Cc, Mem, RAX, Shift, Vm, Width, Xmm};
use crate::emit::{Done, Emitter, Uncovered};
use crate::vector::{SLLD, SRLD, ZERO, shuffle, splat};
use crate::vop::*;

use super::lanes::Shape;

/// MXCSR with every exception masked, denormal numbers taken for zeros, and rounding towards zero.
const MODE: i32 = 0xff_c0;
/// Of its flags: an invalid operation, and a result that is too large.
const FAILED: i32 = 0b1001;
/// Predicates of `VCMPPS`. The first is invalid for every NaN.
const EQUAL: u8 = 0x10;
const NOT_EQUAL: u8 = 0x4;
/// The upper half of each 32 bits.
const UPPER: u32 = 0xffff_0000;

/// An operand, and which of its 32 bits come to each place.
#[derive(Clone, Copy)]
struct Pairs(V, u8);

/// Each at its own place.
const SAME: u8 = 0b11_10_01_00;

impl Emitter<'_> {
    pub(crate) fn brain_float(&mut self, inst: &Inst) -> Done {
        let (op, lanes, vd, vn, vm, idx) = match *inst {
            Inst::Bfcvt { vd, vn } => {
                self.shorten_to_brains(Lanes::One, vd, vn);
                return Ok(());
            }
            Inst::VNarrow {
                op: VNarrowOp::Bfcvtn,
                lanes,
                vd,
                vn,
                ..
            } => {
                self.shorten_to_brains(lanes, vd, vn);
                return Ok(());
            }
            Inst::V3 {
                op,
                lanes,
                vd,
                vn,
                vm,
                ..
            } => (op, lanes, vd, vn, vm, None),
            Inst::VElem {
                op,
                lanes,
                vd,
                vn,
                vm,
                idx,
                ..
            } => (op, lanes, vd, vn, vm, Some(idx)),
            _ => return Err(Uncovered),
        };
        if let V3Op::Bfmlalb | V3Op::Bfmlalt = op {
            self.accumulate_brains(op == V3Op::Bfmlalt, vd, vn, vm, idx);
            return Ok(());
        }
        let [mode, old, new] = [0, 4, 8].map(|at| Mem {
            disp: Self::waiting(0).disp + at,
            ..Self::waiting(0)
        });
        let rounds: &[[u8; 2]] = match (op, idx) {
            (V3Op::Bfdot, None) => &[[SAME, SAME]],
            (V3Op::Bfdot, Some(idx)) => &[[SAME, idx * 0b01_01_01_01]],
            // Each row of `n` by each of `m`: their first halves, then the second.
            (V3Op::Bfmmla, None) => &[
                [0b10_10_00_00, 0b10_00_10_00],
                [0b11_11_01_01, 0b11_01_11_01],
            ],
            _ => return Err(Uncovered),
        };
        self.asm.store_mxcsr(old);
        self.asm.store_imm(Width::B32, mode, MODE);
        // The instruction is not started again from here on, as FPSR is in MXCSR.
        self.asm.load_mxcsr(mode);
        self.asm.raises_none(true);
        let [t, u, w] = self.vector_scratch();
        for (round, &[n, m]) in rounds.iter().enumerate() {
            if round != 0 {
                self.asm.vector_store_all(Self::waiting(2), u);
            }
            self.brain_products([Pairs(vn, n), Pairs(vm, m)]);
            self.add_to_odd(t, u, w, [t, u]);
            let mut sum = t;
            if round != 0 {
                self.asm.vector_load_all(t, Self::waiting(2));
            } else if let Some(home) = self.vector_home(vd).filter(|home| home.0 < 16) {
                sum = home;
            } else {
                let from = self.vector_operand(vd);
                self.vector1(VMOVAPS, t, from);
            }
            self.add_to_odd(sum, w, u, [t, w]);
        }
        self.asm.store_mxcsr(new);
        self.asm.load_mxcsr(old);
        self.asm.raises_none(false);
        self.asm.test_imm(Width::B32, new, FAILED);
        self.rare_if_put_back(Cc::Ne);
        let size = if lanes == Lanes::Full {
            Size::Q
        } else {
            Size::D
        };
        self.vector_end(vd, size, u);
        Ok(())
    }

    /// BFMLALB and BFMLALT: of each two numbers in `n` one, the `upper` or the other.
    fn accumulate_brains(&mut self, upper: bool, vd: V, vn: V, vm: V, idx: Option<u8>) {
        let shape = Shape {
            lanes: Lanes::Full,
            esz: Size::S,
        };
        let [t, u, w] = self.vector_scratch();
        match idx {
            Some(idx) => {
                let from = self.vector_read(vm, u);
                let everywhere = shuffle(|at| match at % 4 {
                    0 | 1 => ZERO,
                    byte => 2 * idx + byte - 2,
                });
                let everywhere = self.asm.constant(everywhere);
                self.asm.vector(VPSHUFB, u, from, everywhere);
            }
            None => self.widen_brains(upper, u, vm),
        }
        let a = self.vector_operand(vd);
        self.vector1(VMOVAPS, t, a);
        self.widen_brains(upper, w, vn);
        if !self.is_checked() {
            self.trap_nans(shape, w, t, w.into());
            self.widen_brains(upper, w, vn);
        }
        self.asm.vector(VFMADD231PS, t, u, w);
        self.check_or_leave_lanes(shape, t, true);
        self.vector_write(vd, t);
    }

    /// BFCVT for one lane; BFCVTN for four, into the lower half, or for `Lanes::Full` BFCVTN2 into the upper.
    fn shorten_to_brains(&mut self, lanes: Lanes, vd: V, vn: V) {
        const LEAST_NORMAL: u32 = 0x0080_0000;
        // From here on the nearest number is infinite.
        const TOO_LARGE: u32 = 0x7f7f_8000;
        const SIGN: u32 = 1 << 31;
        const ROUNDING: i32 = 0b11 << 22;
        const INEXACT: u8 = 4;
        let [t, u, w] = self.vector_scratch();
        let of = |value: u32| splat(Size::S, value.into());
        self.asm
            .test_imm(Width::B32, Mem::state(offset_of!(Cpu, fpcr)), ROUNDING);
        self.rare_if(Cc::Ne);
        let mut n = if lanes == Lanes::One {
            self.vector_read_low(vn, Size::S, w)
        } else {
            self.vector_read(vn, w)
        };
        if lanes == Lanes::One && !self.is_clean(vn, Size::S) {
            self.asm.vector_imm(VINSERTPS, w, n, n, 0b1110);
            n = w;
        }
        // Moved so that the first ordinary number is the least of all, as x86 compares with signs.
        let [magnitude, moved, last] = [
            !SIGN,
            SIGN.wrapping_sub(LEAST_NORMAL),
            (TOO_LARGE - 1 - LEAST_NORMAL) ^ SIGN,
        ]
        .map(|value| self.asm.constant(of(value)));
        self.asm.vector(VPAND, t, n, magnitude);
        self.asm.vector(VPADDD, u, t, moved);
        self.asm.vector(VPCMPGTD, u, u, last);
        let zero = self.asm.constant(0);
        self.asm.vector(VPCMPEQD, t, t, zero);
        self.asm.vector(VPANDN, u, t, u);
        self.asm.general_from(VMOVMSKPS, Width::B32, RAX, u);
        self.asm.test(Width::B32, RAX, RAX);
        self.rare_if(Cc::Ne);

        // Half of the last place, less a bit, and that again if the number below is odd.
        let [one, half] = [1, 0x7fff].map(|value| self.asm.constant(of(value)));
        self.vector_shift(SRLD, t, n, 16);
        self.asm.vector(VPAND, t, t, one);
        self.asm.vector(VPADDD, t, t, n);
        self.asm.vector(VPADDD, t, t, half);
        self.vector_shift(SRLD, t, t, 16);
        let fpsr = Mem::state(offset_of!(Cpu, fpsr));
        if self.is_again() {
            let lost = self.asm.constant(of(!UPPER));
            self.asm.vector(VPAND, u, n, lost);
        } else {
            // Nearly all numbers lose bits, and once that is told there is nothing to tell any more. Whoever only looks waits for nobody.
            self.asm.test_imm(Width::B32, fpsr, 1 << INEXACT);
            self.again_if(Cc::E);
        }
        self.asm.vector(VPACKUSDW, t, t, zero);
        if lanes == Lanes::Full {
            let low = self.vector_read(vd, w);
            self.asm.vector(VPUNPCKLQDQ, t, low, t);
        }
        if self.is_again() {
            // All of `eax` is zero. Nothing traps any more.
            self.vector1(VPTEST, u, u);
            self.asm.set(Cc::Ne, RAX);
            self.asm.shift(Width::B32, Shift::Shl, RAX, INEXACT);
            self.asm.alu_to(Width::B32, Alu::Or, fpsr, RAX);
        }
        let size = match lanes {
            Lanes::One => Size::H,
            Lanes::Low => Size::D,
            Lanes::Full => Size::Q,
        };
        self.vector_write_low(vd, size, t);
    }

    /// `to` = one of each two numbers, as 32-bit ones.
    fn widen_brains(&mut self, upper: bool, to: Xmm, from: V) {
        let from = self.vector_read(from, to);
        if upper {
            let upper = self.asm.constant(splat(Size::S, UPPER.into()));
            self.asm.vector(VPAND, to, from, upper);
        } else {
            self.vector_shift(SLLD, to, from, 16);
        }
    }

    /// The first two scratch registers = the products of the lower halves of each 32 bits, and of the upper.
    /// They are exact, or zero for a denormal one.
    fn brain_products(&mut self, operands: [Pairs; 2]) {
        let [t, u, w] = self.vector_scratch();
        for (operand, to) in operands.into_iter().zip([t, u]) {
            let from = self.pairs_of(operand, to);
            self.vector_shift(SLLD, to, from, 16);
        }
        self.asm.vector(VMULPS, t, t, u);
        for (operand, to) in operands.into_iter().zip([u, w]) {
            let from = self.pairs_of(operand, to);
            let upper = self.asm.constant(splat(Size::S, UPPER.into()));
            self.asm.vector(VPAND, to, from, upper);
        }
        self.asm.vector(VMULPS, u, u, w);
    }

    fn pairs_of(&mut self, Pairs(register, places): Pairs, scratch: Xmm) -> Xmm {
        if places == SAME {
            return self.vector_read(register, scratch);
        }
        let from = self.vector_operand(register);
        self.vector1_imm(VPSHUFD, scratch, from, places);
        scratch
    }

    /// `to = a + b`, rounded to odd. Overwrites the other two, which `a` and `b` may be in this order.
    fn add_to_odd(&mut self, a: Xmm, b: Xmm, to: Xmm, [first, second]: [Xmm; 2]) {
        self.asm.vector(VADDPS, to, a, b);
        let mut kept = Vm::Reg(a);
        if a == first {
            self.asm.vector_store_all(Self::waiting(1), a);
            kept = Self::waiting(1).into();
        }
        self.asm.vector(VSUBPS, first, to, a);
        self.asm.vector_imm(VCMPPS, first, first, b, EQUAL);
        self.asm.vector(VSUBPS, second, to, b);
        self.asm.vector_imm(VCMPPS, second, second, kept, EQUAL);
        self.asm.vector(VANDPS, first, first, second);
        let last = self.asm.constant(splat(Size::S, 1));
        self.asm.vector(VANDNPS, first, first, last);
        // What was too small is zero, and stays it.
        let zero = self.asm.constant(0);
        self.asm.vector_imm(VCMPPS, second, to, zero, NOT_EQUAL);
        self.asm.vector(VANDPS, first, first, second);
        self.asm.vector(VORPS, to, to, first);
    }
}
