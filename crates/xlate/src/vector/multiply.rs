//! Products, alone, with a sum, and of small elements to larger sums; and sums and differences that are
//! twice or half as wide as their sources. Those that saturate are not here.

use a64::{Inst, Lanes, Size, V, V3LongOp, V3Op};

use crate::asm::{Vm, Vop, Xmm};
use crate::emit::{Done, Emitter, Uncovered};
use crate::vop::*;

use super::shift::{PMOVSX, PMOVZX};
use super::{
    PADD, PMAXS, PMAXU, PMINS, PMINU, PSUB, PUNPCKH, SRLW, ZERO, of, shuffle, sign, splat, wider,
};

/// The second operand of a product.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum By {
    Register(V),
    /// One lane of a register, which the third scratch register has in all of its lanes.
    Lane,
}

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn vector_products(&mut self, inst: &Inst) -> Done {
        use V3LongOp::*;
        use V3Op::{Mla, Mls, Mul, Sdot, Smmla, Sudot, Udot, Ummla, Usdot, Usmmla};
        let [_, _, t2] = self.vector_scratch();
        if !self.plan.features.has(state::Features::DOT)
            && let Some(add) = self.unsigned_by_signed()
            && (self.dots(add, inst) || self.matrices(add, inst))
        {
            return Ok(());
        }
        match *inst {
            Inst::V3 {
                op,
                esz,
                lanes,
                vd,
                vn,
                vm,
            } => match op {
                Mul | Mla | Mls => self.multiply_low(op, esz, lanes, [vd, vn], By::Register(vm)),
                Sdot | Udot | Usdot | Sudot => self.dot(op, lanes, [vd, vn], By::Register(vm)),
                Smmla | Ummla | Usmmla => self.multiply_matrices(op, vd, vn, vm),
                _ => return Err(Uncovered),
            },
            Inst::VElem {
                op,
                esz,
                lanes,
                vd,
                vn,
                vm,
                idx,
            } if matches!(op, Mul | Mla | Mls | Sdot | Udot | Usdot | Sudot) => {
                self.spread_lane(esz, t2, vm, idx);
                if matches!(op, Mul | Mla | Mls) {
                    self.multiply_low(op, esz, lanes, [vd, vn], By::Lane);
                } else {
                    self.dot(op, lanes, [vd, vn], By::Lane);
                }
            }
            Inst::V3Long {
                op,
                esz,
                lanes,
                vd,
                vn,
                vm,
            } => match op {
                Smull | Umull | Smlal | Umlal | Smlsl | Umlsl => {
                    self.multiply_long(op, esz, lanes, [vd, vn], By::Register(vm));
                }
                Saddl | Uaddl | Ssubl | Usubl | Saddw | Uaddw | Ssubw | Usubw => {
                    self.add_long(op, esz, lanes, [vd, vn, vm]);
                }
                Addhn | Raddhn | Subhn | Rsubhn => {
                    self.add_upper_half(op, esz, lanes, [vd, vn, vm]);
                }
                Sabdl | Uabdl | Sabal | Uabal => self.differ_long(op, esz, lanes, [vd, vn, vm]),
                Pmull | Sqdmull | Sqdmlal | Sqdmlsl => return Err(Uncovered),
            },
            Inst::VElemLong {
                op: op @ (Smull | Umull | Smlal | Umlal | Smlsl | Umlsl),
                esz,
                lanes,
                vd,
                vn,
                vm,
                idx,
            } => {
                self.spread_lane(esz, t2, vm, idx);
                self.multiply_long(op, esz, lanes, [vd, vn], By::Lane);
            }
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    /// The factors, with the one in the vCPU, if any, second.
    pub(super) fn factors(&mut self, n: V, by: By, scratch: Xmm) -> (Xmm, Vm) {
        let [_, _, t2] = self.vector_scratch();
        match by {
            By::Register(m) => self.vector_either(n, m, scratch),
            By::Lane => (t2, self.vector_operand(n)),
        }
    }

    pub(super) fn factor(&self, by: By) -> Vm {
        let [_, _, t2] = self.vector_scratch();
        match by {
            By::Register(m) => self.vector_operand(m),
            By::Lane => t2.into(),
        }
    }

    // ------------------------------------------------------------------ as wide as the factors

    fn multiply_low(&mut self, op: V3Op, esz: Size, lanes: Lanes, [d, n]: [V; 2], by: By) {
        let [t0, t1, _] = self.vector_scratch();
        let to = self.vector_target(d, lanes, t0);
        let product = if op == V3Op::Mul { to } else { t0 };
        match (esz, by) {
            (Size::B, By::Register(m)) => self.multiply_bytes(product, lanes, n, m),
            _ => {
                let (a, b) = self.factors(n, by, t0);
                let multiply = if esz == Size::H { VPMULLW } else { VPMULLD };
                self.asm.vector(multiply, product, a, b);
            }
        }
        if op == V3Op::Mla {
            let sum = self.vector_operand(d);
            self.asm.vector(of(PADD, esz), to, t0, sum);
        } else if op == V3Op::Mls {
            let sum = self.vector_read(d, t1);
            self.asm.vector(of(PSUB, esz), to, sum, t0);
        }
        self.vector_finish(d, lanes, esz, to);
    }

    /// x86 multiplies no bytes: those at even places and at odd ones as 16 bits.
    fn multiply_bytes(&mut self, to: Xmm, lanes: Lanes, n: V, m: V) {
        let [t0, t1, t2] = self.vector_scratch();
        let (a, b) = (self.vector_operand(n), self.vector_operand(m));
        if lanes == Lanes::Low {
            self.vector1(VPMOVZXBW, t0, a);
            self.vector1(VPMOVZXBW, t1, b);
            self.asm.vector(VPMULLW, t0, t0, t1);
            let low = self
                .asm
                .constant(shuffle(|i| if i < 8 { i * 2 } else { ZERO }));
            return self.asm.vector(VPSHUFB, to, t0, low);
        }
        let a = self.vector_read(n, t0);
        self.vector_shift(SRLW, t1, a, 8);
        self.vector_keep(t2, b, splat(Size::H, 0xff00));
        self.asm.vector(VPMULLW, t1, t1, t2);
        self.asm.vector(VPMULLW, t0, a, b);
        self.vector_keep(t0, t0.into(), splat(Size::H, 0xff));
        self.asm.vector(VPOR, to, t0, t1);
    }

    // ------------------------------------------------------------------ twice as wide

    pub(super) fn multiply_long(
        &mut self,
        op: V3LongOp,
        esz: Size,
        lanes: Lanes,
        [d, n]: [V; 2],
        by: By,
    ) {
        use V3LongOp::*;
        let [t0, t1, _] = self.vector_scratch();
        let (upper, wide) = (lanes == Lanes::Full, wider(esz));
        let to = self.vector_dest(d, t0);
        let signed = matches!(op, Smull | Smlal | Smlsl);
        match op {
            Smull | Umull => self.products(signed, esz, to, n, by, upper),
            Smlal | Umlal => {
                self.products(signed, esz, t0, n, by, upper);
                let sum = self.vector_operand(d);
                self.asm.vector(of(PADD, wide), to, t0, sum);
            }
            _ => {
                self.products(signed, esz, t0, n, by, upper);
                let sum = self.vector_read(d, t1);
                self.asm.vector(of(PSUB, wide), to, sum, t0);
            }
        }
        self.vector_write(d, to);
    }

    /// `to` = the full products of the elements of one half. Changes the first two scratch registers.
    pub(super) fn products(&mut self, signed: bool, esz: Size, to: Xmm, n: V, by: By, upper: bool) {
        let [t0, t1, t2] = self.vector_scratch();
        match (esz, by) {
            (Size::B, By::Register(m)) => {
                self.lengthen(signed, esz, t0, n, upper);
                self.lengthen(signed, esz, t1, m, upper);
                self.asm.vector(VPMULLW, to, t0, t1);
            }
            (Size::B | Size::H, _) => {
                let (a, b) = self.factors(n, by, t0);
                let high = if signed { VPMULHW } else { VPMULHUW };
                self.asm.vector(high, t1, a, b);
                self.asm.vector(VPMULLW, t0, a, b);
                let interleave = if upper { VPUNPCKHWD } else { VPUNPCKLWD };
                self.asm.vector(interleave, to, t0, t1);
            }
            _ => {
                // Each factor in the lower half of 64 bits.
                let pick = if upper { 0b11_11_10_10 } else { 0b01_01_00_00 };
                let a = self.vector_operand(n);
                self.vector1_imm(VPSHUFD, t0, a, pick);
                let mut b = t2;
                if let By::Register(m) = by {
                    let m = self.vector_operand(m);
                    self.vector1_imm(VPSHUFD, t1, m, pick);
                    b = t1;
                }
                let multiply = if signed { VPMULDQ } else { VPMULUDQ };
                self.asm.vector(multiply, to, t0, b);
            }
        }
    }

    /// A sum or difference of longer elements, of which `n` may have them already.
    fn add_long(&mut self, op: V3LongOp, esz: Size, lanes: Lanes, [d, n, m]: [V; 3]) {
        use V3LongOp::*;
        let [t0, t1, _] = self.vector_scratch();
        let (upper, wide) = (lanes == Lanes::Full, wider(esz));
        let to = self.vector_dest(d, t0);
        let signed = matches!(op, Saddl | Ssubl | Saddw | Ssubw);
        self.lengthen(signed, esz, t1, m, upper);
        let a = if matches!(op, Saddl | Uaddl | Ssubl | Usubl) {
            self.lengthen(signed, esz, t0, n, upper);
            t0
        } else {
            self.vector_read(n, t0)
        };
        let table = match op {
            Saddl | Uaddl | Saddw | Uaddw => PADD,
            _ => PSUB,
        };
        self.asm.vector(of(table, wide), to, a, t1);
        self.vector_write(d, to);
    }

    /// The distances of the elements of one half, alone or added.
    fn differ_long(&mut self, op: V3LongOp, esz: Size, lanes: Lanes, [d, n, m]: [V; 3]) {
        use V3LongOp::*;
        let [t0, t1, _] = self.vector_scratch();
        let to = self.vector_dest(d, t0);
        let (min, max) = if matches!(op, Sabdl | Sabal) {
            (of(PMINS, esz), of(PMAXS, esz))
        } else {
            (of(PMINU, esz), of(PMAXU, esz))
        };
        let (a, b) = self.vector_either(n, m, t0);
        self.asm.vector(min, t1, a, b);
        self.asm.vector(max, t0, a, b);
        self.asm.vector(of(PSUB, esz), t0, t0, t1);
        let alone = matches!(op, Sabdl | Uabdl);
        let distance = if alone { to } else { t0 };
        if lanes == Lanes::Full {
            let zero = self.asm.constant(0);
            self.asm.vector(of(PUNPCKH, esz), distance, t0, zero);
        } else {
            self.vector1(of(PMOVZX, esz), distance, t0);
        }
        if !alone {
            let sum = self.vector_operand(d);
            self.asm.vector(of(PADD, wider(esz)), to, t0, sum);
        }
        self.vector_write(d, to);
    }

    /// The upper halves of sums or differences.
    fn add_upper_half(&mut self, op: V3LongOp, esz: Size, lanes: Lanes, [d, n, m]: [V; 3]) {
        use V3LongOp::*;
        let [t0, ..] = self.vector_scratch();
        let wide = wider(esz);
        let (a, b) = (self.vector_read(n, t0), self.vector_operand(m));
        let table = if matches!(op, Addhn | Raddhn) {
            PADD
        } else {
            PSUB
        };
        self.asm.vector(of(table, wide), t0, a, b);
        if matches!(op, Raddhn | Rsubhn) {
            let half = self.asm.constant(splat(wide, sign(esz)));
            self.asm.vector(of(PADD, wide), t0, t0, half);
        }
        self.shorten(esz, esz.bytes() as u8, lanes, d, t0);
    }

    // ------------------------------------------------------------------ four times as wide

    /// Sums of four products of bytes, added.
    fn dot(&mut self, op: V3Op, lanes: Lanes, [d, n]: [V; 2], by: By) {
        let [t0, t1, t2] = self.vector_scratch();
        let to = self.vector_target(d, lanes, t0);
        let q = lanes == Lanes::Full;
        let (a, b) = (self.vector_operand(n), self.factor(by));
        if self.plan.features.has(state::Features::DOT) {
            let (add, first, second) = match op {
                V3Op::Sdot => (VPDPBSSD, a, b),
                V3Op::Udot => (VPDPBUUD, a, b),
                V3Op::Sudot => (VPDPBSUD, a, b),
                _ => (VPDPBSUD, b, a),
            };
            // They have no form for registers 16 to 31. One of the factors may be in the third scratch register, and then the other alone needs another.
            let first = match first {
                Vm::Reg(first) if first.0 < 16 => first,
                first => {
                    self.vector1(VMOVDQA, t1, first);
                    t1
                }
            };
            let second = match second {
                Vm::Reg(second) if second.0 >= 16 => {
                    let low = if first == t1 { t2 } else { t1 };
                    self.asm.vector_copy(low, second);
                    low.into()
                }
                second => second,
            };
            // The sum could be added to at once, but the next one to it would wait five times as long.
            self.vector_set(t0, 0);
            self.asm.vector(add, t0, first, second);
            let sum = self.vector_operand(d);
            self.asm.vector(VPADDD, to, t0, sum);
            return self.vector_finish(d, lanes, Size::S, to);
        }
        if let Some(add) = self.unsigned_by_signed()
            && self.dot_at_once(add, op, [d, n], by)
        {
            return self.vector_finish(d, lanes, Size::S, t0);
        }
        let extend = |signed: bool| -> Vop {
            let table = if signed { PMOVSX } else { PMOVZX };
            of(table, Size::B).wide_if(q)
        };
        self.vector1(extend(matches!(op, V3Op::Sdot | V3Op::Sudot)), t0, a);
        self.vector1(extend(matches!(op, V3Op::Sdot | V3Op::Usdot)), t1, b);
        self.asm.vector(VPMADDWD.wide_if(q), t0, t0, t1);
        if q {
            self.asm.vector_into(VEXTRACTI128, t1, t0, Some(1));
        }
        self.each_second_of(false, t2, t0, t1);
        self.asm.vector(VPADDD, t0, t2, t0);
        let sum = self.vector_operand(d);
        self.asm.vector(VPADDD, to, t0, sum);
        self.vector_finish(d, lanes, Size::S, to);
    }

    /// `VPDPBUSD`, if the CPU has it.
    fn unsigned_by_signed(&self) -> Option<Vop> {
        if self.avx512() {
            return Some(VPDPBUSD);
        }
        let has = self.plan.features.has(state::Features::VNNI);
        has.then_some(VPDPBUSD_VEX)
    }

    /// `VPDPBUSD`, which `add` is, adds the products of an unsigned factor and a signed one, in the first scratch register.
    /// Where both are signed or both are not, one is off by 128 to be the other, and the same number of
    /// times the other factor makes up for it. False: a factor is in memory where it can't be.
    fn dot_at_once(&mut self, add: Vop, op: V3Op, [d, n]: [V; 2], by: By) -> bool {
        let [t0, t1, t2] = self.vector_scratch();
        let (a, b) = (self.vector_operand(n), self.factor(by));
        let bytes = |value| splat(Size::B, value);
        match op {
            V3Op::Usdot | V3Op::Sudot => {
                let (unsigned, signed) = if op == V3Op::Usdot { (a, b) } else { (b, a) };
                let unsigned = match unsigned {
                    Vm::Reg(unsigned) => unsigned,
                    unsigned => {
                        self.vector1(VMOVDQA, t1, unsigned);
                        t1
                    }
                };
                self.vector_set(t0, 0);
                self.asm.vector(add, t0, unsigned, signed);
            }
            V3Op::Udot => {
                let ((Vm::Reg(a), b) | (b, Vm::Reg(a))) = (a, b) else {
                    return false;
                };
                self.vector_flip(t1, b, bytes(0x80));
                self.vector_set(t0, 0);
                self.asm.vector(add, t0, a, t1);
                let half = self.asm.constant(bytes(0x40));
                self.asm.vector(add, t0, a, half);
                self.asm.vector(add, t0, a, half);
            }
            _ => {
                // The lane is overwritten below.
                self.vector_flip(t1, b, bytes(0x80));
                self.vector_set(t0, 0);
                self.asm.vector(add, t0, t1, a);
                self.vector_set(t2, bytes(0x80));
                self.vector_set(t1, 0);
                self.asm.vector(add, t1, t2, a);
                self.asm.vector(VPSUBD, t0, t0, t1);
            }
        }
        let sum = self.vector_operand(d);
        self.asm.vector(VPADDD, t0, t0, sum);
        true
    }

    /// Two rows of eight bytes times two columns, by `add`, which adds the products of four bytes of `first`
    /// and of `second`: the rows and the columns, one of them first. The lower half gets the products of the
    /// first four of the eight, the upper half those of the others.
    fn multiply_matrices_at_once(&mut self, add: Vop, rows_first: bool, [d, n, m]: [V; 3]) {
        let [t0, t1, t2] = self.vector_scratch();
        // What a shuffle of bytes takes for these four words.
        let words = |places: [u128; 4]| {
            let word = |at: u128| 0x0302_0100 + 0x0404_0404 * at;
            (0..)
                .zip(places)
                .fold(0, |all, (n, at)| all | word(at) << (32 * n))
        };
        for (to, from, order) in [
            (t1, n, [[0, 0, 2, 2], [1, 1, 3, 3]]),
            (t2, m, [[0, 2, 0, 2], [1, 3, 1, 3]]),
        ] {
            let from = self.vector_operand(from);
            self.vector1_imm(VPERMQ, to, from, 0b01_00_01_00);
            let order = self.asm.constant_pair(order.map(words));
            self.asm.vector(VPSHUFB.wide(), to, to, order);
        }
        let (first, second) = if rows_first { (t1, t2) } else { (t2, t1) };
        self.vector_set(t0, 0);
        self.asm.vector(add.wide(), t0, first, second);
        self.asm.vector_into(VEXTRACTI128, t1, t0, Some(1));
        self.asm.vector(VPADDD, t0, t0, t1);
        let to = self.vector_dest(d, t0);
        let sum = self.vector_operand(d);
        self.asm.vector(VPADDD, to, t0, sum);
        self.vector_write(d, to);
    }

    /// Two rows of eight bytes times two columns.
    fn multiply_matrices(&mut self, op: V3Op, d: V, n: V, m: V) {
        let [t0, t1, t2] = self.vector_scratch();
        let dot = self.plan.features.has(state::Features::DOT);
        let at_once = match op {
            V3Op::Smmla if dot => Some((VPDPBSSD, true)),
            V3Op::Ummla if dot => Some((VPDPBUUD, true)),
            V3Op::Usmmla if dot => Some((VPDPBSUD, false)),
            // For the other two it takes as long to make up for the sign as this takes without it.
            V3Op::Usmmla => self.unsigned_by_signed().map(|add| (add, true)),
            _ => None,
        };
        if let Some((add, rows_first)) = at_once {
            return self.multiply_matrices_at_once(add, rows_first, [d, n, m]);
        }
        let to = self.vector_dest(d, t0);
        let extend = |signed| of(if signed { PMOVSX } else { PMOVZX }, Size::B).wide();
        let rows = self.vector_operand(n);
        self.vector1(extend(op == V3Op::Smmla), t0, rows);
        let columns = self.vector_operand(m);
        self.vector1(extend(op != V3Op::Ummla), t1, columns);
        self.vector1_imm(VPERMQ, t2, t1, 0b01_00_11_10);
        self.asm.vector(VPMADDWD.wide(), t1, t1, t0);
        self.asm.vector(VPMADDWD.wide(), t2, t2, t0);
        // Each lane has four sums of two products, and each result is four of them. Row 0 times column 0 and
        // row 1 times column 1 came first.
        self.asm
            .vector_imm(VSHUFPS.wide(), t0, t1, t2, 0b10_00_10_00);
        self.asm
            .vector_imm(VSHUFPS.wide(), t1, t1, t2, 0b11_01_11_01);
        self.asm.vector(VPADDD.wide(), t0, t0, t1);
        self.asm.vector_into(VEXTRACTI128, t1, t0, Some(1));
        self.asm.vector_imm(VSHUFPS, t2, t0, t1, 0b00_10_10_00);
        self.asm.vector_imm(VSHUFPS, t0, t0, t1, 0b01_11_11_01);
        self.asm.vector(VPADDD, t0, t0, t2);
        let sum = self.vector_operand(d);
        self.asm.vector(VPADDD, to, t0, sum);
        self.vector_write(d, to);
    }
}
