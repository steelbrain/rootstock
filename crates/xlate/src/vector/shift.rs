//! Shifts, by a constant and by a register, and what changes the size of elements on the way. Those that
//! saturate are not here.

use a64::{Inst, Lanes, Size, V, V3Op, VNarrowOp, VShiftNarrowOp, VShiftOp};

use crate::asm::{Vop, Xmm};
use crate::emit::{Done, Emitter, Uncovered};
use crate::vop::*;

use super::{
    ByImmediate, PADD, PSLL, PSRA, PSRL, PSUB, PUNPCKH, PUNPCKL, SLLW, SRAD, SRLD, SRLQ, SRLW,
    ZERO, of, ones, shuffle, sign, splat, wider,
};

/// Sign and zero extension to elements twice as wide.
pub(super) const PMOVSX: [Vop; 3] = [VPMOVSXBW, VPMOVSXWD, VPMOVSXDQ];
pub(super) const PMOVZX: [Vop; 3] = [VPMOVZXBW, VPMOVZXWD, VPMOVZXDQ];

/// How to shift right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Right {
    pub(super) signed: bool,
    pub(super) round: bool,
}

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn vector_shifts(&mut self, inst: &Inst) -> Done {
        let [t0, ..] = self.vector_scratch();
        match *inst {
            Inst::VShift {
                op,
                esz,
                lanes,
                vd,
                vn,
                amount,
            } => return self.shift_all(op, esz, lanes, [vd, vn], amount),
            Inst::VShiftLong {
                signed,
                esz,
                q,
                vd,
                vn,
                amount,
            } => {
                let to = self.vector_dest(vd, t0);
                if amount == 0 {
                    self.lengthen(signed, esz, to, vn, q);
                } else {
                    self.lengthen(signed, esz, t0, vn, q);
                    self.shift_left(wider(esz), to, t0, amount);
                }
                self.vector_write(vd, to);
            }
            Inst::Shll { esz, q, vd, vn } => {
                let to = self.vector_dest(vd, t0);
                self.vector_set(t0, 0);
                let from = self.vector_operand(vn);
                let interleave = of(if q { PUNPCKH } else { PUNPCKL }, esz);
                self.asm.vector(interleave, to, t0, from);
                self.vector_write(vd, to);
            }
            Inst::VNarrow {
                op: VNarrowOp::Xtn,
                esz,
                lanes,
                vd,
                vn,
            } => {
                let from = self.vector_read(vn, t0);
                self.shorten(esz, 0, lanes, vd, from);
            }
            Inst::VShiftNarrow {
                op: op @ (VShiftNarrowOp::Shrn | VShiftNarrowOp::Rshrn),
                esz,
                lanes,
                vd,
                vn,
                amount,
            } => {
                let wide = wider(esz);
                let mut from = self.vector_read(vn, t0);
                if op == VShiftNarrowOp::Rshrn {
                    let half = self.asm.constant(splat(wide, 1 << (amount - 1)));
                    self.asm.vector(of(PADD, wide), t0, from, half);
                    from = t0;
                }
                if amount % 8 == 0 {
                    self.shorten(esz, amount / 8, lanes, vd, from);
                } else {
                    self.vector_shift(of(PSRL, wide), t0, from, amount);
                    self.shorten(esz, 0, lanes, vd, t0);
                }
            }
            Inst::V3 {
                op: op @ (V3Op::Sshl | V3Op::Ushl | V3Op::Srshl | V3Op::Urshl),
                esz,
                lanes,
                vd,
                vn,
                vm,
            } => {
                let how = Right {
                    signed: matches!(op, V3Op::Sshl | V3Op::Srshl),
                    round: matches!(op, V3Op::Srshl | V3Op::Urshl),
                };
                self.shift_each(how, esz, lanes, [vd, vn, vm]);
            }
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    // ------------------------------------------------------------------ longer and shorter

    /// `to` = the elements of one half of `from`, each in one twice as wide.
    pub(super) fn lengthen(&mut self, signed: bool, esz: Size, to: Xmm, from: V, upper: bool) {
        let extend = of(if signed { PMOVSX } else { PMOVZX }, esz);
        if let Some(slot) = self.vector_part(from, if upper { 8 } else { 0 }) {
            return self.vector1(extend, to, slot);
        }
        let home = self.vector_read(from, to);
        if !upper {
            return self.vector1(extend, to, home);
        }
        if !signed {
            let zero = self.asm.constant(0);
            self.asm.vector(of(PUNPCKH, esz), to, home, zero);
        } else if esz == Size::S {
            self.vector1_imm(VPSHUFD, to, home, 0b1110_1110);
            self.vector1(extend, to, to);
        } else {
            self.asm.vector(of(PUNPCKH, esz), to, home, home);
            self.vector_shift(of(PSRA, wider(esz)), to, to, esz.bits() as u8);
        }
    }

    /// `d` = of each element of `from`, which is twice `esz` wide, the `esz` from byte `at` on.
    pub(super) fn shorten(&mut self, esz: Size, at: u8, lanes: Lanes, d: V, from: Xmm) {
        let [t0, ..] = self.vector_scratch();
        let bytes = esz.bytes() as u8;
        let mask = shuffle(|i| {
            if i < 8 {
                i / bytes * 2 * bytes + i % bytes + at
            } else {
                ZERO
            }
        });
        let mask = self.asm.constant(mask);
        if lanes == Lanes::Low {
            let to = self.vector_dest(d, t0);
            self.asm.vector(VPSHUFB, to, from, mask);
            self.vector_write_low(d, Size::D, to);
        } else {
            self.asm.vector(VPSHUFB, t0, from, mask);
            self.vector_upper(d, t0);
        }
    }

    /// The upper half of `d` = the lower half of `from`.
    pub(super) fn vector_upper(&mut self, d: V, from: Xmm) {
        if let Some(slot) = self.vector_part(d, 8) {
            self.asm.vector_store(VMOVQ_STORE, slot, from);
        } else {
            let home = self.vector_dest(d, from);
            self.asm.vector(VPUNPCKLQDQ, home, home, from);
        }
        self.vector_is_now(d, Size::Q);
    }

    // ------------------------------------------------------------------ by a constant

    fn shift_all(&mut self, op: VShiftOp, esz: Size, lanes: Lanes, [d, n]: [V; 2], by: u8) -> Done {
        use VShiftOp::*;
        let [t0, ..] = self.vector_scratch();
        let to = self.vector_target(d, lanes, t0);
        let right = Right {
            signed: matches!(op, Sshr | Srshr | Ssra | Srsra),
            round: matches!(op, Srshr | Urshr | Srsra | Ursra),
        };
        match op {
            Sshr | Ushr | Srshr | Urshr => {
                let from = self.vector_read(n, t0);
                self.shift_right(right, esz, to, from, by);
            }
            Ssra | Usra | Srsra | Ursra => {
                let from = self.vector_read(n, t0);
                self.shift_right(right, esz, t0, from, by);
                let sum = self.vector_operand(d);
                self.asm.vector(of(PADD, esz), to, t0, sum);
            }
            Shl => {
                let from = self.vector_read(n, t0);
                self.shift_left(esz, to, from, by);
            }
            Sri | Sli => self.shift_into(op == Sri, esz, to, [d, n], by),
            Sqshl | Uqshl | Sqshlu => return Err(Uncovered),
        }
        self.vector_finish(d, lanes, esz, to);
        Ok(())
    }

    /// SRI and SLI: the bits of `d` that the shift leaves empty stay.
    fn shift_into(&mut self, right: bool, esz: Size, to: Xmm, [d, n]: [V; 2], by: u8) {
        let [t0, t1, _] = self.vector_scratch();
        let shifted = match right {
            true if u32::from(by) == esz.bits() => 0,
            true => ones(esz) >> by,
            false => ones(esz) << by,
        };
        let mask = splat(esz, shifted);
        if mask == 0 || mask == !0 {
            let from = self.vector_read(if mask == 0 { d } else { n }, t0);
            return self.asm.vector_copy(to, from);
        }
        let from = self.vector_read(n, t0);
        self.vector_shift(of(if right { PSRL } else { PSLL }, esz), t0, from, by);
        if esz == Size::B {
            // The bits that came from the neighbour.
            self.vector_keep(t0, t0.into(), mask);
        }
        let old = self.vector_operand(d);
        self.vector_keep(t1, old, !mask);
        self.asm.vector(VPOR, to, t0, t1);
    }

    pub(super) fn shift_left(&mut self, esz: Size, to: Xmm, from: Xmm, by: u8) {
        match (by, esz) {
            (0, _) => self.asm.vector_copy(to, from),
            (1, _) => self.asm.vector(of(PADD, esz), to, from, from),
            (_, Size::B) if self.plan.features.has(state::Features::GFNI) => {
                self.bits_of_bytes(to, from, |bit| bit.checked_sub(by));
            }
            (_, Size::B) => {
                self.vector_shift(SLLW, to, from, by);
                self.vector_keep(to, to.into(), splat(esz, 0xff << by));
            }
            _ => self.vector_shift(of(PSLL, esz), to, from, by),
        }
    }

    /// Bit `i` of each byte from its bit `source(i)`, or zero.
    fn bits_of_bytes(&mut self, to: Xmm, from: Xmm, source: impl Fn(u8) -> Option<u8>) {
        // The row for bit 0 is the highest byte.
        let row = |bit: u8| source(bit).map_or(0, |from| 1u64 << from);
        let rows = (0..8).fold(0, |all, bit| all | row(bit) << (8 * (7 - bit)));
        let rows = self.asm.constant(splat(Size::D, rows));
        self.asm.vector_imm(VGF2P8AFFINEQB, to, from, rows, 0);
    }

    /// `to = from >> by`, by at most an element's bits. It changes the other two scratch registers;
    /// `from` is none of these.
    pub(super) fn shift_right(&mut self, how: Right, esz: Size, to: Xmm, from: Xmm, by: u8) {
        let [_, t1, _] = self.vector_scratch();
        let Right { signed, round } = how;
        let shift = of(if signed { PSRA } else { PSRL }, esz);
        match (signed, round) {
            _ if esz == Size::B => self.shift_bytes_right(how, to, from, by),
            (true, false) if esz == Size::D && !self.avx512() => self.shift_quads(to, from, by),
            (_, false) => self.vector_shift(shift, to, from, by),
            (false, true) if esz == Size::H => {
                // The average with zero rounds up.
                let zero = self.asm.constant(0);
                let mut from = from;
                if by > 1 {
                    self.vector_shift(SRLW, t1, from, by - 1);
                    from = t1;
                }
                self.asm.vector(VPAVGW, to, from, zero);
            }
            (true, true) if esz == Size::H && by < 16 => {
                let factor = self.asm.constant(splat(esz, 1 << (15 - by)));
                self.asm.vector(VPMULHRSW, to, from, factor);
            }
            // At most half in size: it rounds to zero.
            (true, true) if u32::from(by) == esz.bits() => self.vector_set(to, 0),
            (false, true) if u32::from(by) == esz.bits() => {
                self.vector_shift(shift, to, from, by - 1);
            }
            (true, true) if esz == Size::D && !self.avx512() => {
                // As an unsigned number, which has 2^63 more, and 2^63 >> by more after the shift.
                self.vector_flip(t1, from.into(), splat(esz, sign(esz)));
                let unsigned = Right {
                    signed: false,
                    round,
                };
                self.shift_right_rounded(unsigned, esz, t1, t1, by);
                let more = self.asm.constant(splat(esz, sign(esz) >> by));
                self.asm.vector(VPSUBQ, to, t1, more);
            }
            _ => self.shift_right_rounded(how, esz, to, from, by),
        }
    }

    /// For S and D, by less than their bits. `from` may be the second scratch register.
    fn shift_right_rounded(&mut self, how: Right, esz: Size, to: Xmm, from: Xmm, by: u8) {
        let [_, t1, t2] = self.vector_scratch();
        let shift = of(if how.signed { PSRA } else { PSRL }, esz);
        if by == 1 {
            // Half of a number rounded up is all of it less half of it rounded down. Adding first could overflow.
            self.vector_shift(shift, t2, from, 1);
            self.asm.vector(of(PSUB, esz), to, from, t2);
        } else {
            self.vector_shift(shift, t1, from, by - 1);
            let minus_one = self.asm.constant(!0);
            self.asm.vector(of(PSUB, esz), t1, t1, minus_one);
            self.vector_shift(shift, to, t1, 1);
        }
    }

    /// The signed shift of D, which AVX2 does not have.
    fn shift_quads(&mut self, to: Xmm, from: Xmm, by: u8) {
        const UPPER_WORDS: u8 = 0b11_11_01_01;
        let [_, t1, t2] = self.vector_scratch();
        match by {
            ..32 => {
                self.vector_shift(SRAD, t1, from, by);
                self.vector_shift(SRLQ, t2, from, by);
            }
            32 => {
                self.vector1_imm(VPSHUFD, t2, from, UPPER_WORDS);
                self.vector_shift(SRAD, t1, t2, 31);
            }
            33..63 => {
                self.vector_shift(SRAD, t1, from, 31);
                self.vector_shift(SRAD, t2, from, by - 32);
                self.vector1_imm(VPSHUFD, t2, t2, UPPER_WORDS);
            }
            _ => {
                self.vector1_imm(VPSHUFD, t2, from, UPPER_WORDS);
                return self.vector_shift(SRAD, to, t2, 31);
            }
        }
        self.asm.vector_imm(VPBLENDD, to, t2, t1, 0b1010);
    }

    fn shift_bytes_right(&mut self, how: Right, to: Xmm, from: Xmm, by: u8) {
        let [_, t1, _] = self.vector_scratch();
        let left = |by: u8| splat(Size::B, 0xff >> by);
        let gfni = self.plan.features.has(state::Features::GFNI);
        match how {
            Right {
                signed: true,
                round: false,
            } => {
                if gfni {
                    return self.bits_of_bytes(to, from, |bit| Some((bit + by).min(7)));
                }
                if by >= 7 {
                    self.vector_set(t1, 0);
                    return self.asm.vector(VPCMPGTB, to, t1, from);
                }
                // Flip the sign where the shift put it, and subtract it again.
                self.vector_shift(SRLW, t1, from, by);
                self.vector_keep(t1, t1.into(), left(by));
                let sign = splat(Size::B, 0x80 >> by);
                self.vector_flip(t1, t1.into(), sign);
                let sign = self.asm.constant(sign);
                self.asm.vector(VPSUBB, to, t1, sign);
            }
            Right { round: false, .. } => {
                if by == 8 {
                    return self.vector_set(to, 0);
                }
                self.vector_shift(SRLW, to, from, by);
                self.vector_keep(to, to.into(), left(by));
            }
            Right { signed: true, .. } if by == 8 => self.vector_set(to, 0),
            Right { signed, .. } => {
                let mut from = from;
                if signed {
                    // As an unsigned number, which has 128 more.
                    self.vector_flip(t1, from.into(), splat(Size::B, 0x80));
                    from = t1;
                }
                if by > 1 {
                    self.vector_shift(SRLW, t1, from, by - 1);
                    self.vector_keep(t1, t1.into(), left(by - 1));
                    from = t1;
                }
                let zero = self.asm.constant(0);
                if signed {
                    self.asm.vector(VPAVGB, t1, from, zero);
                    let more = self.asm.constant(splat(Size::B, 0x80 >> by));
                    self.asm.vector(VPSUBB, to, t1, more);
                } else {
                    self.asm.vector(VPAVGB, to, from, zero);
                }
            }
        }
    }

    // ------------------------------------------------------------------ by a register

    /// The signed byte at the bottom of each element of `m` says how far: to the left, or to the right
    /// where it is negative.
    fn shift_each(&mut self, how: Right, esz: Size, lanes: Lanes, all: [V; 3]) {
        match esz {
            Size::B => self.shift_each_byte(how, lanes, all),
            Size::H if !self.avx512() => self.shift_each_half(how, lanes, all),
            Size::S | Size::D if !how.signed => {
                self.shift_each_unsigned(how.round, esz, lanes, all)
            }
            Size::H if !how.signed => self.shift_each_unsigned(how.round, esz, lanes, all),
            Size::D if !self.avx512() => self.shift_each_quad(how.round, lanes, all),
            _ => self.shift_each_signed(how.round, esz, lanes, all),
        }
    }

    /// In 16 bits, to the left by 8 more; the result is the upper byte.
    fn shift_each_byte(&mut self, how: Right, lanes: Lanes, [d, n, m]: [V; 3]) {
        let [t0, t1, t2] = self.vector_scratch();
        let q = lanes == Lanes::Full;
        let mut by = self.vector_operand(m);
        if how.signed && !how.round {
            // Further than by 8 to the right changes nothing.
            self.vector_set(t1, splat(Size::B, 0xf8));
            self.asm.vector(VPMAXSB, t1, t1, by);
            by = t1.into();
        }
        let extend = if how.signed { VPMOVSXBW } else { VPMOVZXBW };
        if self.avx512() {
            self.vector1(VPMOVSXBW.wide_if(q), t1, by);
            let more = self.asm.constant_twice(splat(Size::H, 8));
            self.asm.vector(VPADDW.wide_if(q), t1, t1, more);
            let from = self.vector_operand(n);
            self.vector1(extend.wide_if(q), t0, from);
            self.asm.vector(VPSLLVW.wide_if(q), t0, t0, t1);
        } else {
            // A product with a power of two, which a table has. Counts out of range find 0.
            self.vector1(VPMOVZXBW.wide_if(q), t1, by);
            let twice = self.asm.constant_twice(shuffle(|i| i & !1));
            self.asm.vector(VPSHUFB.wide_if(q), t1, t1, twice);
            let more = self.asm.constant_twice(splat(Size::H, 8));
            self.asm.vector(VPADDB.wide_if(q), t1, t1, more);
            let out = self.asm.constant_twice(splat(Size::B, 0x70));
            self.asm.vector(VPADDUSB.wide_if(q), t1, t1, out);
            let powers = shuffle(|i| if i < 8 { 1 << i } else { 0 });
            let powers = self.asm.constant_twice(powers);
            // Constants are aligned to 16 bytes, not to 32.
            self.vector1(VMOVUPS.wide_if(q), t2, powers);
            self.asm.vector(VPSHUFB.wide_if(q), t1, t2, t1);
            let from = self.vector_operand(n);
            self.vector1(extend.wide_if(q), t0, from);
            self.asm.vector(VPMULLW.wide_if(q), t0, t0, t1);
        }
        if how.round {
            let half = self.asm.constant_twice(splat(Size::H, 0x80));
            self.asm.vector(VPADDW.wide_if(q), t0, t0, half);
        }
        self.vector_shift(SRLW.wide_if(q), t0, t0, 8);
        let to = self.vector_target(d, lanes, t0);
        if self.avx512() {
            self.asm.vector_into(VPMOVWB.wide_if(q), to, t0, None);
        } else {
            if q {
                self.asm.vector_into(VEXTRACTI128, t1, t0, Some(1));
            }
            self.asm.vector(VPACKUSWB, to, t0, t1);
        }
        self.vector_finish(d, lanes, Size::B, to);
    }

    /// The same for 16 bits, in 32.
    fn shift_each_half(&mut self, how: Right, lanes: Lanes, [d, n, m]: [V; 3]) {
        let [t0, t1, _] = self.vector_scratch();
        let to = self.vector_target(d, lanes, t0);
        let q = lanes == Lanes::Full;
        let by = self.vector_operand(m);
        let sixteen = splat(Size::H, 16);
        if how.signed && !how.round {
            // Further than by 16 to the right changes nothing.
            self.vector_set(t1, splat(Size::H, 0xf0));
            self.asm.vector(VPMAXSB, t1, t1, by);
            let sixteen = self.asm.constant(sixteen);
            self.asm.vector(VPADDB, t1, t1, sixteen);
        } else {
            self.vector_set(t1, sixteen);
            self.asm.vector(VPADDB, t1, t1, by);
        }
        self.vector_keep(t1, t1.into(), splat(Size::H, 0xff));
        self.vector1(VPMOVZXWD.wide_if(q), t1, t1);
        let from = self.vector_operand(n);
        let extend = if how.signed { VPMOVSXWD } else { VPMOVZXWD };
        self.vector1(extend.wide_if(q), t0, from);
        self.asm.vector(VPSLLVD.wide_if(q), t0, t0, t1);
        if how.round {
            let half = self.asm.constant_twice(splat(Size::S, 0x8000));
            self.asm.vector(VPADDD.wide_if(q), t0, t0, half);
        }
        self.vector_shift(SRLD.wide_if(q), t0, t0, 16);
        if q {
            self.asm.vector_into(VEXTRACTI128, t1, t0, Some(1));
        }
        self.asm.vector(VPACKUSDW, to, t0, t1);
        self.vector_finish(d, lanes, Size::H, to);
    }

    /// `to` = how far to the left, or 256 less that. Its negative is one `VPSIGNB` with -1 away.
    fn shift_counts(&mut self, esz: Size, to: Xmm, m: V) {
        let by = self.vector_operand(m);
        self.vector_keep(to, by, splat(esz, 0xff));
    }

    /// For H, S and D. Counts out of range give 0, so both ways may be or-ed.
    fn shift_each_unsigned(&mut self, round: bool, esz: Size, lanes: Lanes, [d, n, m]: [V; 3]) {
        let [t0, t1, t2] = self.vector_scratch();
        let to = self.vector_target(d, lanes, t0);
        let (left, right) = match esz {
            Size::H => (VPSLLVW, VPSRLVW),
            Size::S => (VPSLLVD, VPSRLVD),
            _ => (VPSLLVQ, VPSRLVQ),
        };
        if round {
            return self.shift_each_rounded([left, right], of(PSRL, esz), esz, lanes, [d, n, m]);
        }
        let minus_one = self.asm.constant(!0);
        self.shift_counts(esz, t0, m);
        self.asm.vector(VPSIGNB, t1, t0, minus_one);
        let from = self.vector_read(n, t2);
        self.asm.vector(right, t1, from, t1);
        self.asm.vector(left, t0, from, t0);
        self.asm.vector(VPOR, to, t0, t1);
        self.vector_finish(d, lanes, esz, to);
    }

    /// The same rounded, for signed numbers too: `halve` is the shift to the right by a constant.
    fn shift_each_rounded(
        &mut self,
        [left, right]: [Vop; 2],
        halve: ByImmediate,
        esz: Size,
        lanes: Lanes,
        [d, n, m]: [V; 3],
    ) {
        let [t0, t1, t2] = self.vector_scratch();
        let to = self.vector_target(d, lanes, t0);
        self.shift_counts(esz, t0, m);
        // By one less, which is the complement, and then half of that rounded up. Of a count to the left it is so far that nothing
        // but copies of the sign are left, and half of -1 rounded up is 0 as well.
        self.vector_flip(t1, t0.into(), splat(esz, 0xff));
        let from = self.vector_read(n, t2);
        self.asm.vector(right, t1, from, t1);
        self.asm.vector(left, t0, from, t0);
        self.vector_shift(halve, t2, t1, 1);
        self.asm.vector(of(PSUB, esz), t1, t1, t2);
        self.asm.vector(VPOR, to, t0, t1);
        self.vector_finish(d, lanes, esz, to);
    }

    /// `d` = t1 where the count is negative, and else t0.
    fn shift_pick(&mut self, esz: Size, lanes: Lanes, d: V, m: V) {
        let [t0, t1, t2] = self.vector_scratch();
        let to = self.vector_target(d, lanes, t0);
        let by = self.vector_read(m, t2);
        self.vector_shift(of(PSLL, esz), t2, by, esz.bits() as u8 - 8);
        self.vector_blend(esz, to, t0, t1, t2);
        self.vector_finish(d, lanes, esz, to);
    }

    /// For H, S and D.
    fn shift_each_signed(&mut self, round: bool, esz: Size, lanes: Lanes, [d, n, m]: [V; 3]) {
        let [t0, t1, t2] = self.vector_scratch();
        let (left, right) = match esz {
            Size::H => (VPSLLVW, VPSRAVW),
            Size::S => (VPSLLVD, VPSRAVD),
            _ => (VPSLLVQ, VPSRAVQ),
        };
        if round {
            return self.shift_each_rounded([left, right], of(PSRA, esz), esz, lanes, [d, n, m]);
        }
        self.shift_counts(esz, t0, m);
        let from = self.vector_read(n, t2);
        let minus_one = self.asm.constant(!0);
        self.asm.vector(VPSIGNB, t1, t0, minus_one);
        self.asm.vector(right, t1, from, t1);
        self.asm.vector(left, t0, from, t0);
        self.shift_pick(esz, lanes, d, m);
    }

    /// For D without AVX-512, which has no signed shift: with the sign's bits flipped, before and after.
    fn shift_each_quad(&mut self, round: bool, lanes: Lanes, [d, n, m]: [V; 3]) {
        let [t0, t1, t2] = self.vector_scratch();
        let from = self.vector_operand(n);
        self.vector_set(t2, 0);
        self.asm.vector(VPCMPGTQ, t2, t2, from);
        self.asm.vector(VPXOR, t1, t2, from);
        self.shift_counts(Size::D, t0, m);
        if round {
            // As in `shift_each_rounded`. Of what the flipped number -1 - z is, half rounded up is half of z rounded up, negative.
            self.vector_flip(t0, t0.into(), splat(Size::D, 0xff));
            self.asm.vector(VPSRLVQ, t1, t1, t0);
            self.vector_shift(SRLQ, t0, t1, 1);
            self.asm.vector(VPSUBQ, t1, t1, t0);
            self.asm.vector(VPXOR, t1, t1, t2);
            self.asm.vector(VPSUBQ, t1, t1, t2);
            self.shift_counts(Size::D, t0, m);
            let from = self.vector_read(n, t2);
            self.asm.vector(VPSLLVQ, t0, from, t0);
            let to = self.vector_target(d, lanes, t0);
            self.asm.vector(VPOR, to, t0, t1);
            return self.vector_finish(d, lanes, Size::D, to);
        }
        let minus_one = self.asm.constant(!0);
        self.asm.vector(VPSIGNB, t0, t0, minus_one);
        self.asm.vector(VPSRLVQ, t1, t1, t0);
        self.asm.vector(VPXOR, t1, t1, t2);
        self.shift_counts(Size::D, t0, m);
        let from = self.vector_read(n, t2);
        self.asm.vector(VPSLLVQ, t0, from, t0);
        self.shift_pick(Size::D, lanes, d, m);
    }
}
