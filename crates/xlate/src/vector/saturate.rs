//! What saturates: a result out of an element's range becomes the limit on its side, and sets FPSR.QC.
//!
//! Every emitter here makes a mask of what saturated, or anything that is zero where nothing did, and
//! [`Emitter::saturated`] adds it to one of [`Cpu::qc`]: no branch, and no flag of x86 lost.

use core::mem::offset_of;

use a64::{Inst, Lanes, Size, V, V2Op, V3LongOp, V3Op, VNarrowOp, VShiftNarrowOp, VShiftOp};
use state::Cpu;

use crate::asm::{Mem, Vop, Xmm};
use crate::emit::{Done, Emitter, Uncovered};
use crate::vop::*;

use super::multiply::By;
use super::shift::{PMOVSX, Right};
use super::{
    PABS, PADD, PCMPEQ, PCMPGT, PMAXS, PMAXU, PMINU, PSLL, PSRA, PSRL, PSUB, SLLD, SLLQ, SLLW,
    SRAD, SRAW, SRLD, SRLQ, SRLW, covered, of, ones, sign, splat, wider,
};

const PADDS: [Vop; 2] = [VPADDSB, VPADDSW];
const PADDUS: [Vop; 2] = [VPADDUSB, VPADDUSW];
const PSUBS: [Vop; 2] = [VPSUBSB, VPSUBSW];
const PSUBUS: [Vop; 2] = [VPSUBUSB, VPSUBUSW];

/// Each pair's upper word at the lower's place too, for `VPSHUFD`.
const UPPER_WORDS: u8 = 0b11_11_01_01;

/// The lanes of the wide side where the narrow side has `lanes`.
fn wide_lanes(lanes: Lanes) -> Lanes {
    match lanes {
        Lanes::One => Lanes::One,
        Lanes::Low | Lanes::Full => Lanes::Full,
    }
}

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn vector_saturating(&mut self, inst: &Inst) -> Done {
        use V3LongOp::{Sqdmlal, Sqdmlsl, Sqdmull};
        use V3Op::*;
        let [t0, _, t2] = self.vector_scratch();
        match *inst {
            Inst::V3 {
                op,
                esz,
                lanes,
                vd,
                vn,
                vm,
            } => match op {
                Sqadd | Uqadd | Sqsub | Uqsub => self.add_saturating(op, esz, lanes, [vd, vn, vm]),
                Sqdmulh | Sqrdmulh | Sqrdmlah | Sqrdmlsh => {
                    self.multiply_high(op, esz, lanes, [vd, vn], By::Register(vm));
                }
                Sqshl | Uqshl | Sqrshl | Uqrshl => {
                    let how = Right {
                        signed: matches!(op, Sqshl | Sqrshl),
                        round: matches!(op, Sqrshl | Uqrshl),
                    };
                    match esz {
                        Size::H => self.shift_halves_saturating(how, lanes, [vd, vn, vm]),
                        Size::S => self.shift_words_saturating(how, lanes, [vd, vn, vm]),
                        // No program is known that has them where it takes long.
                        Size::B | Size::D | Size::Q => self.operate(),
                    }
                }
                _ => return Err(Uncovered),
            },
            Inst::VElem {
                op: op @ (Sqdmulh | Sqrdmulh | Sqrdmlah | Sqrdmlsh),
                esz,
                lanes,
                vd,
                vn,
                vm,
                idx,
            } => {
                if esz == Size::H || matches!(op, Sqdmulh | Sqrdmulh) {
                    self.spread_lane(esz, t2, vm, idx);
                }
                self.multiply_high(op, esz, lanes, [vd, vn], By::Lane);
            }
            Inst::V3Long {
                op: op @ (Sqdmull | Sqdmlal | Sqdmlsl),
                esz,
                lanes,
                vd,
                vn,
                vm,
            } => self.multiply_twice(op, esz, lanes, [vd, vn], By::Register(vm)),
            Inst::VElemLong {
                op: op @ (Sqdmull | Sqdmlal | Sqdmlsl),
                esz,
                lanes,
                vd,
                vn,
                vm,
                idx,
            } => {
                self.spread_lane(esz, t2, vm, idx);
                self.multiply_twice(op, esz, lanes, [vd, vn], By::Lane);
            }
            Inst::V2 {
                op,
                esz,
                lanes,
                vd,
                vn,
            } => match op {
                V2Op::Sqabs | V2Op::Sqneg => self.negate_saturating(op, esz, lanes, vd, vn),
                V2Op::Suqadd | V2Op::Usqadd => self.add_other_sign(op, esz, lanes, vd, vn),
                _ => return Err(Uncovered),
            },
            Inst::VNarrow {
                op: op @ (VNarrowOp::Sqxtn | VNarrowOp::Uqxtn | VNarrowOp::Sqxtun),
                esz,
                lanes,
                vd,
                vn,
            } => {
                if let Some(other) = self.upper_half_too(inst) {
                    self.narrow_both(op, None, esz, vd, [vn, other]);
                    return Ok(());
                }
                let from = self.vector_read(vn, t0);
                self.asm.vector_copy(t0, from);
                self.narrow_saturating(op, esz, lanes, vd);
            }
            Inst::VShiftNarrow {
                op,
                esz,
                lanes,
                vd,
                vn,
                amount,
            } => {
                use VShiftNarrowOp::*;
                let (signed, round, narrow) = match op {
                    Sqshrn => (true, false, VNarrowOp::Sqxtn),
                    Uqshrn => (false, false, VNarrowOp::Uqxtn),
                    Sqrshrn => (true, true, VNarrowOp::Sqxtn),
                    Uqrshrn => (false, true, VNarrowOp::Uqxtn),
                    Sqshrun => (true, false, VNarrowOp::Sqxtun),
                    Sqrshrun => (true, true, VNarrowOp::Sqxtun),
                    Shrn | Rshrn => return Err(Uncovered),
                };
                // By one, a sum on the way could overflow.
                if !(round && amount == 1)
                    && let Some(other) = self.upper_half_too(inst)
                {
                    let how = Right { signed, round };
                    self.narrow_both(narrow, Some((how, amount)), esz, vd, [vn, other]);
                    return Ok(());
                }
                let from = self.vector_read(vn, t0);
                self.shift_right(Right { signed, round }, wider(esz), t0, from, amount);
                self.narrow_saturating(narrow, esz, lanes, vd);
            }
            Inst::VShift {
                op: op @ (VShiftOp::Sqshl | VShiftOp::Uqshl | VShiftOp::Sqshlu),
                esz,
                lanes,
                vd,
                vn,
                amount,
            } => {
                if op == VShiftOp::Sqshl {
                    self.shift_left_signed(esz, lanes, [vd, vn], amount);
                } else {
                    let signed = op == VShiftOp::Sqshlu;
                    self.shift_left_unsigned(signed, esz, lanes, [vd, vn], amount);
                }
            }
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    /// Sets QC if any bit of `by` is set in the lanes. Changes `by`.
    fn saturated(&mut self, by: Xmm, lanes: Lanes, esz: Size) {
        if lanes != Lanes::Full {
            self.vector_keep(by, by.into(), covered(lanes, esz));
        }
        // With one place for all, each instruction would wait until the one before it has stored that, and no two could overlap.
        let qc = Mem::state(offset_of!(Cpu, qc) + 16 * self.next_qc);
        self.next_qc = (self.next_qc + 1) % Cpu::QCS;
        self.asm.vector(VPOR, by, by, qc);
        self.asm.vector_store_all(qc, by);
    }

    // ------------------------------------------------------------------ sums

    fn add_saturating(&mut self, op: V3Op, esz: Size, lanes: Lanes, [d, n, m]: [V; 3]) {
        use V3Op::*;
        let [t0, t1, t2] = self.vector_scratch();
        let subtract = matches!(op, Sqsub | Uqsub);
        let plain = of(if subtract { PSUB } else { PADD }, esz);
        let half = splat(esz, sign(esz));
        if esz <= Size::H {
            // x86 has it, and it saturated where the plain one differs.
            let table = match op {
                Sqadd => PADDS,
                Uqadd => PADDUS,
                Sqsub => PSUBS,
                _ => PSUBUS,
            };
            let (a, b) = (self.vector_read(n, t2), self.vector_operand(m));
            self.asm.vector(of(table, esz), t0, a, b);
            self.asm.vector(plain, t1, a, b);
            self.asm.vector(VPXOR, t1, t1, t0);
            self.saturated(t1, lanes, esz);
        } else if matches!(op, Sqadd | Sqsub) {
            let b = self.vector_read(m, t0);
            self.asm.vector_copy(t0, b);
            self.add_signed(subtract, esz, lanes, n);
        } else if esz == Size::S || self.avx512() {
            let to = self.vector_target(d, lanes, t0);
            if op == Uqadd {
                // n + min(m, max - n)
                let (a, b) = (self.vector_operand(n), self.vector_operand(m));
                self.vector_flip(t0, a, !0);
                self.asm.vector(of(PMINU, esz), t0, t0, b);
                self.asm.vector(VPXOR, t1, t0, b);
                self.saturated(t1, lanes, esz);
                self.asm.vector(plain, to, t0, a);
            } else {
                // max(n, m) - m
                let (a, b) = self.vector_either(n, m, t0);
                self.asm.vector(of(PMAXU, esz), t0, a, b);
                let a = self.vector_operand(n);
                self.asm.vector(VPXOR, t1, t0, a);
                self.saturated(t1, lanes, esz);
                let b = self.vector_operand(m);
                self.asm.vector(plain, to, t0, b);
            }
            return self.vector_finish(d, lanes, esz, to);
        } else {
            // A carry shows as a sum below n, and a borrow as n below m.
            let (a, b) = (self.vector_read(n, t0), self.vector_operand(m));
            self.asm.vector(plain, t0, a, b);
            let a = self.vector_operand(n);
            self.vector_flip(t1, a, half);
            self.vector_flip(t2, if op == Uqadd { t0.into() } else { b }, half);
            if op == Uqadd {
                self.asm.vector(VPCMPGTQ, t1, t1, t2);
                self.asm.vector(VPOR, t0, t0, t1);
            } else {
                self.asm.vector(VPCMPGTQ, t1, t2, t1);
                self.asm.vector(VPANDN, t0, t1, t0);
            }
            self.saturated(t1, lanes, esz);
        }
        self.vector_finish(d, lanes, esz, t0);
    }

    /// For S and D: `t0 = n + t0`, or `n - t0`, signed.
    fn add_signed(&mut self, subtract: bool, esz: Size, lanes: Lanes, n: V) {
        let [t0, t1, t2] = self.vector_scratch();
        let a = self.vector_operand(n);
        // Out of range is what has another sign than n, where the operands' signs were alike for a sum,
        // or not for a difference.
        self.asm.vector(VPXOR, t1, t0, a);
        if subtract {
            let a = self.vector_read(n, t2);
            self.asm.vector(of(PSUB, esz), t0, a, t0);
            self.asm.vector(VPXOR, t2, a, t0);
            self.asm.vector(VPAND, t1, t1, t2);
        } else {
            self.asm.vector(of(PADD, esz), t0, t0, a);
            self.asm.vector(VPXOR, t2, t0, a);
            self.asm.vector(VPANDN, t1, t1, t2);
        }
        // The limit is on the side that the wrong sign is not.
        let half = splat(esz, sign(esz));
        if esz == Size::S || self.avx512() {
            // All bits as the sign, where it is wrong, and then that flipped: a count of -1 is as good as one of 31.
            self.vector_keep(t1, t1.into(), half & covered(lanes, esz));
            self.vector_shift(of(PSRA, esz), t2, t1, esz.bits() as u8 - 1);
            let shift = if esz == Size::S { VPSRAVD } else { VPSRAVQ };
            self.asm.vector(shift, t0, t0, t2);
            self.asm.vector(VPXOR, t0, t0, t1);
        } else {
            self.vector1_imm(VPSHUFD, t2, t0, UPPER_WORDS);
            self.vector_shift(SRAD, t2, t2, 31);
            self.vector_flip(t2, t2.into(), half);
            self.vector_blend(esz, t0, t0, t2, t1);
            self.vector_keep(t1, t1.into(), half & covered(lanes, esz));
        }
        self.saturated(t1, Lanes::Full, esz);
    }

    /// SUQADD and USQADD: `d`, of one kind, plus `n`, of the other.
    fn add_other_sign(&mut self, op: V2Op, esz: Size, lanes: Lanes, d: V, n: V) {
        let [t0, t1, t2] = self.vector_scratch();
        let signed = op == V2Op::Suqadd;
        let half = splat(esz, sign(esz));
        let (old, a) = (self.vector_operand(d), self.vector_operand(n));
        if esz <= Size::H {
            // With the range of `d` moved by half, one of x86's saturating sums does it.
            self.vector_flip(t0, old, half);
            let table = if signed { PADDUS } else { PADDS };
            self.asm.vector(of(table, esz), t0, t0, a);
            self.vector_flip(t0, t0.into(), half);
            let a = self.vector_read(n, t1);
            self.asm.vector(of(PADD, esz), t1, a, old);
            self.asm.vector(VPXOR, t1, t1, t0);
            self.saturated(t1, lanes, esz);
        } else if signed {
            // Too large is a sum below `d`.
            let a = self.vector_read(n, t0);
            self.asm.vector(of(PADD, esz), t0, a, old);
            let old = self.vector_read(d, t1);
            self.vector_compare(PCMPGT, esz, t1, old, t0);
            let most = self.asm.constant(!half);
            self.vector_blend(esz, t0, t0, most, t1);
            self.saturated(t1, lanes, esz);
        } else {
            let a = self.vector_read(n, t0);
            self.asm.vector(of(PADD, esz), t0, a, old);
            // t1: whether the sum is below `d` as unsigned numbers, which is the carry.
            self.vector_flip(t1, old, half);
            self.vector_flip(t2, t0.into(), half);
            self.asm.vector(of(PCMPGT, esz), t1, t1, t2);
            // With a negative `n` there should be one, and else none. Where that is wrong the result is
            // ones for a carry, and else zero.
            self.vector_set(t2, 0);
            let a = self.vector_operand(n);
            self.vector_compare(PCMPGT, esz, t2, t2, a);
            self.asm.vector(VPXOR, t2, t2, t1);
            self.vector_blend(esz, t0, t0, t1, t2);
            self.saturated(t2, lanes, esz);
        }
        self.vector_finish(d, lanes, esz, t0);
    }

    /// SQABS and SQNEG. The smallest number has no negative: its bits flipped are the largest one.
    fn negate_saturating(&mut self, op: V2Op, esz: Size, lanes: Lanes, d: V, n: V) {
        let [t0, t1, t2] = self.vector_scratch();
        let smallest = self.asm.constant(splat(esz, sign(esz)));
        let from = self.vector_read(n, t2);
        self.vector_compare(PCMPEQ, esz, t1, from, smallest);
        if op == V2Op::Sqneg {
            self.vector_set(t0, 0);
            self.asm.vector(of(PSUB, esz), t0, t0, from);
        } else if esz == Size::D && !self.avx512() {
            self.vector_set(t0, 0);
            self.asm.vector(VPCMPGTQ, t0, t0, from);
            self.asm.vector(VPXOR, t2, t0, from);
            self.asm.vector(VPSUBQ, t0, t2, t0);
        } else {
            self.vector1(of(PABS, esz), t0, from);
        }
        self.asm.vector(VPXOR, t0, t0, t1);
        self.saturated(t1, lanes, esz);
        self.vector_finish(d, lanes, esz, t0);
    }

    // ------------------------------------------------------------------ products

    /// The upper halves of twice the products, alone or with a sum.
    fn multiply_high(&mut self, op: V3Op, esz: Size, lanes: Lanes, [d, n]: [V; 2], by: By) {
        use V3Op::*;
        let [t0, t1, t2] = self.vector_scratch();
        if matches!(op, Sqrdmlah | Sqrdmlsh) {
            return if esz == Size::H {
                self.add_products_high(op == Sqrdmlah, lanes, [d, n], by);
            } else {
                self.operate();
            };
        }
        let round = op == Sqrdmulh;
        let (a, b) = self.factors(n, by, t0);
        if esz == Size::H {
            if round {
                self.asm.vector(VPMULHRSW, t0, a, b);
            } else {
                self.asm.vector(VPMULHW, t1, a, b);
                self.asm.vector(VPMULLW, t0, a, b);
                self.asm.vector(VPADDW, t1, t1, t1);
                self.vector_shift(SRLW, t0, t0, 15);
                self.asm.vector(VPOR, t0, t0, t1);
            }
        } else {
            // The even words, and then the odd ones.
            self.asm.vector(VPMULDQ, t0, a, b);
            let both = lanes != Lanes::One;
            let half = splat(Size::D, 1 << 31);
            if both {
                let a = self.vector_operand(n);
                self.vector1_imm(VPSHUFD, t1, a, UPPER_WORDS);
                if by != By::Lane {
                    let b = self.factor(by);
                    self.vector1_imm(VPSHUFD, t2, b, UPPER_WORDS);
                }
                self.asm.vector(VPMULDQ, t1, t1, t2);
                self.asm.vector(VPADDQ, t1, t1, t1);
            }
            self.asm.vector(VPADDQ, t0, t0, t0);
            if round {
                let half = self.asm.constant(half);
                self.asm.vector(VPADDQ, t0, t0, half);
                if both {
                    self.asm.vector(VPADDQ, t1, t1, half);
                }
            }
            self.vector1_imm(VPSHUFD, t0, t0, UPPER_WORDS);
            if both {
                self.asm.vector_imm(VPBLENDD, t0, t0, t1, 0b1010);
            }
        }
        self.square_of_smallest(esz, lanes);
        self.vector_finish(d, lanes, esz, t0);
    }

    /// Of all products taken twice only the square of the smallest number is out of range, and only it
    /// gives the smallest number in `t0`: the largest one instead, and QC.
    fn square_of_smallest(&mut self, esz: Size, lanes: Lanes) {
        let [t0, t1, _] = self.vector_scratch();
        let smallest = self.asm.constant(splat(esz, sign(esz)));
        self.asm.vector(of(PCMPEQ, esz), t1, t0, smallest);
        self.asm.vector(VPXOR, t0, t0, t1);
        self.saturated(t1, lanes, esz);
    }

    /// SQRDMLAH and SQRDMLSH for H: 2nm + d * 2^16, or less 2nm, rounded, in halves of these numbers.
    fn add_products_high(&mut self, add: bool, lanes: Lanes, [d, n]: [V; 2], by: By) {
        let [t0, t1, t2] = self.vector_scratch();
        // One VPMADDWD has nm - d * 2^15. For the sum, !d instead of d gives nm + (d + 1) * 2^15, and
        // for the difference the result is taken from the rounding.
        let factor = self.asm.constant(splat(Size::H, 0x8000));
        let round = if add {
            0x4000_u64.wrapping_sub(0x8000)
        } else {
            0x4000
        };
        let halves: &[(Xmm, Vop)] = if lanes == Lanes::Full {
            &[(t0, VPUNPCKLWD), (t1, VPUNPCKHWD)]
        } else {
            &[(t0, VPUNPCKLWD)]
        };
        if by == By::Lane {
            self.asm.vector(VPUNPCKLWD, t2, t2, factor);
        }
        for &(to, interleave) in halves {
            let (a, old) = (self.vector_read(n, to), self.vector_operand(d));
            self.asm.vector(interleave, to, a, old);
            if add {
                self.vector_flip(to, to.into(), splat(Size::S, 0xffff_0000));
            }
            if let By::Register(m) = by {
                let b = self.vector_read(m, t2);
                self.asm.vector(interleave, t2, b, factor);
            }
            self.asm.vector(VPMADDWD, to, to, t2);
            if add {
                let round = self.asm.constant(splat(Size::S, round));
                self.asm.vector(VPADDD, to, to, round);
            }
        }
        for &(to, _) in halves {
            if !add {
                self.vector_set(t2, splat(Size::S, round));
                self.asm.vector(VPSUBD, to, t2, to);
            }
            self.vector_shift(SRAD, to, to, 15);
            // It fits if it is from 0 to 0xffff once half the range is added.
            let half = self.asm.constant(splat(Size::S, 0x8000));
            self.asm.vector(VPADDD, t2, to, half);
            self.vector_shift(SRLD, t2, t2, 16);
            self.saturated(t2, wide_lanes(lanes), Size::S);
        }
        let upper = if lanes == Lanes::Full {
            t1.into()
        } else {
            self.asm.constant(0)
        };
        self.asm.vector(VPACKSSDW, t0, t0, upper);
        if lanes == Lanes::Low {
            self.vector_write_low(d, Size::D, t0);
        } else {
            self.vector_finish(d, lanes, Size::H, t0);
        }
    }

    /// SQDMULL, SQDMLAL and SQDMLSL.
    fn multiply_twice(&mut self, op: V3LongOp, esz: Size, lanes: Lanes, [d, n]: [V; 2], by: By) {
        let [t0, ..] = self.vector_scratch();
        let (wide, result) = (wider(esz), wide_lanes(lanes));
        self.products(true, esz, t0, n, by, lanes == Lanes::Full);
        self.asm.vector(of(PADD, wide), t0, t0, t0);
        self.square_of_smallest(wide, result);
        if op != V3LongOp::Sqdmull {
            self.add_signed(op == V3LongOp::Sqdmlsl, wide, result, d);
        }
        self.vector_finish(d, result, wide, t0);
    }

    // ------------------------------------------------------------------ half as wide

    /// The source of the next instruction, if that is this one for the upper half, as SQRSHRN2 is behind SQRSHRN. It is then part of
    /// this one.
    fn upper_half_too(&mut self, inst: &Inst) -> Option<V> {
        let next = self.next()?;
        // What both have to have in common, the half and the source.
        let parts = |inst: Inst| match inst {
            Inst::VNarrow {
                op,
                esz,
                lanes,
                vd,
                vn,
            } => Some(((Some(op), None, esz, vd, 0), lanes, vn)),
            Inst::VShiftNarrow {
                op,
                esz,
                lanes,
                vd,
                vn,
                amount,
            } => Some(((None, Some(op), esz, vd, amount), lanes, vn)),
            _ => None,
        };
        let (same, Lanes::Low, _) = parts(*inst)? else {
            return None;
        };
        let (other, Lanes::Full, from) = parts(next)? else {
            return None;
        };
        let (_, _, esz, d, _) = same;
        if other != same || esz == Size::S || from == d {
            return None;
        }
        self.fuse();
        Some(from)
    }

    /// `d` = the elements of both, which are twice `esz` wide, shifted to the right first, each as near as `esz` gets. Not of D to S.
    ///
    /// A number fits an unsigned element if its upper half is zero, and a signed one if that is so once half of the range is added.
    /// So one test does for both sources.
    fn narrow_both(
        &mut self,
        op: VNarrowOp,
        shift: Option<(Right, u8)>,
        esz: Size,
        d: V,
        [n, m]: [V; 2],
    ) {
        let [t0, t1, t2] = self.vector_scratch();
        let wide = wider(esz);
        let signed = op == VNarrowOp::Sqxtn;
        let half = splat(wide, sign(esz));
        let upper = splat(wide, ones(esz) << esz.bits());
        // x86 takes the numbers for signed ones, whatever they become.
        let to_unsigned = of([VPACKUSWB, VPACKUSDW], esz);
        if let Some((how, by)) = shift {
            let add = if signed { half } else { 0 };
            for (to, from) in [(t0, n), (t1, m)] {
                let from = self.vector_read(from, to);
                self.shift_and_add(how, wide, to, from, by, add);
            }
            let to = self.vector_dest(d, t2);
            self.asm.vector(to_unsigned, to, t0, t1);
            if signed {
                self.vector_flip(to, to.into(), splat(esz, sign(esz)));
            }
            self.vector_write(d, to);
            self.asm.vector(VPOR, t0, t0, t1);
        } else if signed {
            let half = self.asm.constant(half);
            for (to, from) in [(t0, n), (t1, m)] {
                let from = self.vector_read(from, to);
                self.asm.vector(of(PADD, wide), to, from, half);
            }
            self.asm.vector(VPOR, t0, t0, t1);
        } else {
            let (a, b) = self.vector_either(n, m, t0);
            self.asm.vector(VPOR, t0, a, b);
        }
        self.vector_keep(t0, t0.into(), upper);
        self.saturated(t0, Lanes::Full, wide);
        if shift.is_some() {
            return;
        }
        let to = self.vector_dest(d, t0);
        if op == VNarrowOp::Uqxtn {
            let most = self.asm.constant(splat(wide, ones(esz)));
            for (to, from) in [(t0, n), (t1, m)] {
                let from = self.vector_read(from, to);
                self.asm.vector(of(PMINU, wide), to, from, most);
            }
            self.asm.vector(to_unsigned, to, t0, t1);
        } else {
            let pack = if signed {
                of([VPACKSSWB, VPACKSSDW], esz)
            } else {
                to_unsigned
            };
            let (a, b) = (self.vector_read(n, t0), self.vector_operand(m));
            self.asm.vector(pack, to, a, b);
        }
        self.vector_write(d, to);
    }

    /// `to = (from >> by) + add`, for H and S, by less than their bits, and by more than one if it is rounded.
    fn shift_and_add(&mut self, how: Right, esz: Size, to: Xmm, from: Xmm, by: u8, add: u128) {
        let right = of(if how.signed { PSRA } else { PSRL }, esz);
        let sum = of(PADD, esz);
        if how.round && (esz != Size::H || !how.signed) {
            // By one less, then by one with the last bit added, and what else is to be added along with that.
            self.vector_shift(right, to, from, by - 1);
            let both = self.asm.constant(splat(esz, 1) + (add << 1));
            self.asm.vector(sum, to, to, both);
            return self.vector_shift(right, to, to, 1);
        }
        if how.round {
            let factor = self.asm.constant(splat(esz, 1 << (15 - by)));
            self.asm.vector(VPMULHRSW, to, from, factor);
        } else {
            self.vector_shift(right, to, from, by);
        }
        if add != 0 {
            let add = self.asm.constant(add);
            self.asm.vector(sum, to, to, add);
        }
    }

    /// `d` = the elements of `t0`, which are twice `esz` wide, each as near as `esz` gets.
    fn narrow_saturating(&mut self, op: VNarrowOp, esz: Size, lanes: Lanes, d: V) {
        let [t0, t1, t2] = self.vector_scratch();
        let (wide, from) = (wider(esz), wide_lanes(lanes));
        if esz == Size::S && !self.avx512() {
            self.narrow_quads(op, lanes);
            return self.narrowed(false, esz, lanes, d);
        }
        let zero = self.asm.constant(0);
        let signed = op == VNarrowOp::Sqxtn;
        if esz == Size::S {
            let mut wide = t0;
            if op == VNarrowOp::Sqxtun {
                self.asm.vector(VPMAXSQ, t2, t0, zero);
                wide = t2;
            }
            let narrow = if signed { VPMOVSQD } else { VPMOVUSQD };
            self.asm.vector_into(narrow, t1, wide, None);
        } else if op == VNarrowOp::Uqxtn {
            // x86 packs only signed numbers.
            let most = self.asm.constant(splat(wide, ones(esz)));
            self.asm.vector(of(PMINU, wide), t1, t0, most);
            self.asm.vector(VPXOR, t2, t1, t0);
            self.saturated(t2, from, wide);
            // A single one is in its place already.
            if lanes != Lanes::One {
                self.asm
                    .vector(of([VPACKUSWB, VPACKUSDW], esz), t1, t1, zero);
            }
            return self.narrowed(true, esz, lanes, d);
        } else {
            let table = if signed {
                [VPACKSSWB, VPACKSSDW]
            } else {
                [VPACKUSWB, VPACKUSDW]
            };
            self.asm.vector(of(table, esz), t1, t0, zero);
        }
        if signed {
            // It saturated where the way back gives another number.
            self.vector1(of(PMOVSX, esz), t2, t1);
            self.asm.vector(VPXOR, t2, t2, t0);
            self.saturated(t2, from, wide);
        } else {
            // And here where the upper half is not zero.
            let upper = splat(wide, ones(esz) << esz.bits());
            self.vector_keep(t2, t0.into(), upper & covered(from, wide));
            self.saturated(t2, Lanes::Full, wide);
        }
        self.narrowed(true, esz, lanes, d);
    }

    /// From D to S, in `t1`, without AVX-512. An element fits by what its upper word is.
    fn narrow_quads(&mut self, op: VNarrowOp, lanes: Lanes) {
        let [t0, t1, t2] = self.vector_scratch();
        if lanes == Lanes::One {
            self.asm.vector_copy(t1, t0);
        } else {
            self.vector1_imm(VPSHUFD, t1, t0, 0b10_00_10_00);
        }
        self.vector1_imm(VPSHUFD, t0, t0, 0b11_01_11_01);
        // What is above the result is a copy of it, or not looked at.
        let counts = if lanes == Lanes::One {
            Lanes::One
        } else {
            Lanes::Low
        };
        if op == VNarrowOp::Sqxtn {
            // The upper word is copies of the lower's sign.
            self.vector_shift(SRAD, t2, t1, 31);
            self.asm.vector(VPCMPEQD, t2, t2, t0);
            self.vector_shift(SRAD, t0, t0, 31);
            self.vector_flip(t0, t0.into(), splat(Size::S, !sign(Size::S)));
            self.vector_blend(Size::S, t1, t0, t1, t2);
            self.vector_flip(t2, t2.into(), !0);
            return self.saturated(t2, counts, Size::S);
        }
        if op == VNarrowOp::Sqxtun {
            self.vector_shift(SRAD, t2, t0, 31);
        }
        // The upper word is zero, or else all bits are set, and none if the number was negative.
        let zero = self.asm.constant(0);
        self.asm.vector(VPCMPEQD, t0, t0, zero);
        self.vector_flip(t0, t0.into(), !0);
        self.asm.vector(VPOR, t1, t1, t0);
        if op == VNarrowOp::Sqxtun {
            self.asm.vector(VPANDN, t1, t2, t1);
        }
        self.saturated(t0, counts, Size::S);
    }

    /// `d` = the narrow elements in the lower half of `t1`; `clean`: the upper half is zero.
    fn narrowed(&mut self, clean: bool, esz: Size, lanes: Lanes, d: V) {
        let [_, t1, _] = self.vector_scratch();
        match lanes {
            Lanes::Full => self.vector_upper(d, t1),
            Lanes::Low if clean => self.vector_write_low(d, Size::D, t1),
            Lanes::Low | Lanes::One => self.vector_finish(d, lanes, esz, t1),
        }
    }

    // ------------------------------------------------------------------ to the left by a constant

    /// SQSHL.
    fn shift_left_signed(&mut self, esz: Size, lanes: Lanes, [d, n]: [V; 2], by: u8) {
        let [t0, t1, t2] = self.vector_scratch();
        if by == 0 {
            let from = self.vector_read(n, t0);
            self.asm.vector_copy(t0, from);
            return self.vector_finish(d, lanes, esz, t0);
        }
        let from = self.vector_read(n, t2);
        // t0: the shifted number; t1: ones where it fits.
        match esz {
            Size::B => {
                let most = self.asm.constant(splat(esz, 0x7f >> by));
                self.asm.vector(VPMINSB, t1, from, most);
                let least = self.asm.constant(splat(esz, !(0x7f >> by)));
                self.asm.vector(VPMAXSB, t1, t1, least);
                self.vector_compare(PCMPEQ, esz, t1, t1, from);
                self.vector_shift(SLLW, t0, from, by);
                self.vector_keep(t0, t0.into(), splat(esz, 0xff << by));
            }
            Size::D => {
                // The top bits are all alike if this sum has none of them.
                let add = self.asm.constant(splat(esz, 1 << (63 - by)));
                self.asm.vector(VPADDQ, t1, from, add);
                self.vector_shift(SRLQ, t1, t1, 64 - by);
                let zero = self.asm.constant(0);
                self.asm.vector(VPCMPEQQ, t1, t1, zero);
                self.vector_shift(SLLQ, t0, from, by);
            }
            _ => {
                self.vector_shift(of(PSLL, esz), t0, from, by);
                self.vector_shift(of(PSRA, esz), t1, t0, by);
                self.vector_compare(PCMPEQ, esz, t1, t1, from);
            }
        }
        // t2: the limit on the number's side.
        let most = splat(esz, !sign(esz));
        match esz {
            Size::H => {
                self.vector_shift(SRAW, t2, from, 15);
                self.vector_flip(t2, t2.into(), most);
            }
            Size::S => {
                self.vector_shift(SRAD, t2, from, 31);
                self.vector_flip(t2, t2.into(), most);
            }
            _ => {
                // Ones where it is not negative.
                let minus_one = self.asm.constant(!0);
                self.vector_compare(PCMPGT, esz, t2, from, minus_one);
                self.vector_flip(t2, t2.into(), !most);
            }
        }
        self.vector_blend(Size::B, t0, t2, t0, t1);
        self.vector_flip(t1, t1.into(), !0);
        self.saturated(t1, lanes, esz);
        self.vector_finish(d, lanes, esz, t0);
    }

    /// UQSHL and, for signed numbers, SQSHLU.
    fn shift_left_unsigned(
        &mut self,
        signed: bool,
        esz: Size,
        lanes: Lanes,
        [d, n]: [V; 2],
        by: u8,
    ) {
        let [t0, t1, t2] = self.vector_scratch();
        let mut from = self.vector_read(n, t2);
        let zero = self.asm.constant(0);
        if signed {
            // What is negative becomes zero.
            if esz == Size::D {
                self.vector_compare(PCMPGT, esz, t0, from, zero);
                self.asm.vector(VPAND, t0, t0, from);
            } else {
                self.asm.vector(of(PMAXS, esz), t0, from, zero);
            }
            self.asm.vector(VPXOR, t1, t0, from);
            self.saturated(t1, lanes, esz);
            from = t0;
        }
        if by == 0 {
            self.asm.vector_copy(t0, from);
            return self.vector_finish(d, lanes, esz, t0);
        }
        // t1: ones where it fits.
        if esz == Size::D {
            self.vector_shift(SRLQ, t1, from, 64 - by);
            self.asm.vector(VPCMPEQQ, t1, t1, zero);
        } else {
            let most = self.asm.constant(splat(esz, ones(esz) >> by));
            self.asm.vector(of(PMINU, esz), t1, from, most);
            self.vector_compare(PCMPEQ, esz, t1, t1, from);
        }
        self.vector_shift(of(PSLL, esz), t0, from, by);
        if esz == Size::B {
            self.vector_keep(t0, t0.into(), splat(esz, 0xff << by));
        }
        self.vector_flip(t1, t1.into(), !0);
        self.asm.vector(VPOR, t0, t0, t1);
        self.saturated(t1, lanes, esz);
        self.vector_finish(d, lanes, esz, t0);
    }

    // ------------------------------------------------------------------ by a register

    /// SQSHL, UQSHL, SQRSHL and UQRSHL of S.
    fn shift_words_saturating(&mut self, how: Right, lanes: Lanes, [d, n, m]: [V; 3]) {
        const S: Size = Size::S;
        let [t0, t1, t2] = self.vector_scratch();
        // t1: to the left. t2: ones where that and back is the same number, so where it fits. Counts from 32 on, and those to the
        // right are among them, make it 0.
        self.shift_counts(S, t0, m);
        let from = self.vector_read(n, t2);
        self.asm.vector(VPSLLVD, t1, from, t0);
        let back = if how.signed { VPSRAVD } else { VPSRLVD };
        self.asm.vector(back, t2, t1, t0);
        let from = self.vector_operand(n);
        self.vector_compare(PCMPEQ, S, t2, t2, from);
        if how.signed {
            // The limit on the number's side.
            let from = self.vector_read(n, t0);
            self.vector_shift(SRAD, t0, from, 31);
            self.vector_flip(t0, t0.into(), splat(S, !sign(S)));
            self.vector_blend(S, t0, t0, t1, t2);
        } else {
            self.vector_flip(t0, t2.into(), !0);
            self.asm.vector(VPOR, t0, t0, t1);
        }
        // What goes to the right fits.
        let by = self.vector_read(m, t1);
        self.vector_shift(SLLD, t1, by, 24);
        self.vector_shift(SRAD, t1, t1, 31);
        self.asm.vector(VPOR, t1, t1, t2);
        self.vector_flip(t1, t1.into(), !0);
        self.saturated(t1, lanes, S);
        self.shift_counts(S, t1, m);
        let (right, halve) = if how.signed {
            (VPSRAVD, SRAD)
        } else {
            (VPSRLVD, SRLD)
        };
        if how.round {
            // By one less, and then half of that rounded up.
            self.vector_flip(t1, t1.into(), splat(S, 0xff));
        } else {
            let minus_one = self.asm.constant(!0);
            self.asm.vector(VPSIGNB, t1, t1, minus_one);
        }
        let from = self.vector_read(n, t2);
        self.asm.vector(right, t1, from, t1);
        if how.round {
            self.vector_shift(halve, t2, t1, 1);
            self.asm.vector(VPSUBD, t1, t1, t2);
        }
        // Not into the register at once: beyond the 16th that is done by `k1`, which nobody keeps once QC is written.
        let by = self.vector_read(m, t2);
        self.vector_shift(SLLD, t2, by, 24);
        self.vector_blend(S, t0, t0, t1, t2);
        self.vector_finish(d, lanes, S, t0);
    }

    /// The same of H, in 32 bits.
    fn shift_halves_saturating(&mut self, how: Right, lanes: Lanes, [d, n, m]: [V; 3]) {
        const S: Size = Size::S;
        let [t0, t1, t2] = self.vector_scratch();
        let q = lanes == Lanes::Full;
        let extend = if how.signed { VPMOVSXWD } else { VPMOVZXWD };
        self.shift_counts(Size::H, t0, m);
        self.vector1(VPMOVZXWD.wide_if(q), t0, t0);
        // t1: to the left, by at most 16: then all but 0 are out of range, and stay in 32 bits.
        let most = self.asm.constant_twice(splat(S, 16));
        self.asm.vector(VPMINUD.wide_if(q), t2, t0, most);
        let from = self.vector_operand(n);
        self.vector1(extend.wide_if(q), t1, from);
        self.asm.vector(VPSLLVD.wide_if(q), t1, t1, t2);
        // t2: to the right.
        let from = self.vector_operand(n);
        self.vector1(extend.wide_if(q), t2, from);
        let (right, halve) = if how.signed {
            (VPSRAVD, SRAD)
        } else {
            (VPSRLVD, SRLD)
        };
        if how.round {
            let bits = self.asm.constant_twice(splat(S, 0xff));
            self.asm.vector(VPXOR.wide_if(q), t0, t0, bits);
            self.asm.vector(right.wide_if(q), t2, t2, t0);
            self.vector_shift(halve.wide_if(q), t0, t2, 1);
            self.asm.vector(VPSUBD.wide_if(q), t2, t2, t0);
        } else {
            let minus_one = self.asm.constant_twice(!0);
            self.asm.vector(VPSIGNB.wide_if(q), t0, t0, minus_one);
            self.asm.vector(right.wide_if(q), t2, t2, t0);
        }
        let by = self.vector_operand(m);
        self.vector1(VPMOVZXWD.wide_if(q), t0, by);
        self.vector_shift(SLLD.wide_if(q), t0, t0, 24);
        let where_right = t0.0 << 4;
        self.asm
            .vector_imm(VBLENDVPS.wide_if(q), t1, t1, t2, where_right);
        // t0: what is in range. t1: something where that is another number.
        if how.signed {
            let most = self.asm.constant_twice(splat(S, 0x7fff));
            self.asm.vector(VPMINSD.wide_if(q), t0, t1, most);
            let least = self.asm.constant_twice(splat(S, !0x7fff));
            self.asm.vector(VPMAXSD.wide_if(q), t0, t0, least);
        } else {
            let most = self.asm.constant_twice(splat(S, 0xffff));
            self.asm.vector(VPMINUD.wide_if(q), t0, t1, most);
        }
        self.asm.vector(VPXOR.wide_if(q), t1, t1, t0);
        for (halves, pack) in [
            (t0, if how.signed { VPACKSSDW } else { VPACKUSDW }),
            (t1, VPACKSSDW),
        ] {
            if q {
                self.asm.vector_into(VEXTRACTI128, t2, halves, Some(1));
            }
            self.asm.vector(pack, halves, halves, t2);
        }
        self.saturated(t1, lanes, Size::H);
        self.vector_finish(d, lanes, Size::H, t0);
    }
}

#[cfg(test)]
mod tests {
    use state::{BIAS, Features, Plan};
    use unit::{Ctx, NoPeek, Unit, Words};

    use super::*;
    use crate::{Request, translate};

    /// At one place each would wait for the one before it, 6 to 9 cycles.
    #[test]
    fn instructions_that_follow_each_other_tell_of_saturation_at_different_places() {
        // SQADD V0.8H, V1.8H, V2.8H
        let words = [0x4e62_0c20; Cpu::QCS];
        for features in [Features::default(), Features::AVX512] {
            let mut unit = Unit::default();
            let request = Request {
                words: &words,
                entry: 0,
                ctx: Ctx::default(),
                tagged: &[],
                ends: &Words::NONE,
                splits: &Words::NONE,
                plan: &Plan::new(features),
                limit: words.len() as u32,
            };
            translate(&request, &mut NoPeek, &mut unit);
            for n in 0..Cpu::QCS {
                let place = (offset_of!(Cpu, qc) + 16 * n - BIAS) as u32;
                let uses = unit.code.windows(4).filter(|&at| at == place.to_le_bytes());
                assert_eq!(uses.count(), 2, "place {n} is read and written once");
            }
        }
    }
}
