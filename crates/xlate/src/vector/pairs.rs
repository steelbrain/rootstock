//! Two or three instructions as one, where a CPU with longer registers needs fewer steps than one for each.
//!
//! ARM code makes elements twice as wide in two halves: `UMULL` and `UMULL2`, with the same sources. All
//! products then fit in one `ymm` register, or both halves come from the same two multiplications. `UZP2`
//! behind them takes the upper halves of the products, as code does that divides by a constant: these are
//! there already.

use a64::{Inst, Lanes, Size, V, V3LongOp, V3Op};

use super::multiply::By;
use super::shift::{PMOVSX, PMOVZX};
use super::{PADD, PMAXS, PMAXU, PMINS, PMINU, PSLL, PSUB, SRLQ, of, wider};
use crate::asm::Xmm;
use crate::emit::{Done, Emitter, Uncovered};
use crate::vop::*;

/// Half of a pair.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Half {
    op: What,
    esz: Size,
    upper: bool,
    d: V,
    n: V,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum What {
    Long(V3LongOp, V),
    /// With one lane of the second register.
    ByLane(V3LongOp, V, u8),
    Shift {
        signed: bool,
        by: u8,
    },
}

impl Half {
    fn new(inst: &Inst) -> Option<Half> {
        use V3LongOp::*;
        let (op, esz, upper, d, n) = match *inst {
            Inst::V3Long {
                op:
                    op @ (Smull | Umull | Smlal | Umlal | Smlsl | Umlsl | Saddl | Uaddl | Ssubl | Usubl
                    | Sabdl | Uabdl | Sabal | Uabal),
                esz,
                lanes,
                vd,
                vn,
                vm,
            } if esz != Size::D => (What::Long(op, vm), esz, lanes == Lanes::Full, vd, vn),
            Inst::VElemLong {
                op: op @ (Smull | Umull | Smlal | Umlal | Smlsl | Umlsl),
                esz,
                lanes,
                vd,
                vn,
                vm,
                idx,
            } => {
                let upper = lanes == Lanes::Full;
                (What::ByLane(op, vm, idx), esz, upper, vd, vn)
            }
            Inst::VShiftLong {
                signed,
                esz,
                q,
                vd,
                vn,
                amount: by,
            } => (What::Shift { signed, by }, esz, q, vd, vn),
            _ => return None,
        };
        Some(Half {
            op,
            esz,
            upper,
            d,
            n,
        })
    }

    fn reads(self, register: V) -> bool {
        let m = match self.op {
            What::Long(_, m) | What::ByLane(_, m, _) => m,
            What::Shift { .. } => self.n,
        };
        register == self.n || register == m
    }
}

impl Emitter<'_> {
    /// The instructions of this module, with those behind them.
    pub(crate) fn vector_pairs(&mut self, inst: &Inst) -> Done {
        use V3LongOp::*;
        if self.sums_of_products(inst).is_ok() {
            return Ok(());
        }
        let first = Half::new(inst).ok_or(Uncovered)?;
        let next = self.next().ok_or(Uncovered)?;
        let second = Half::new(&next).ok_or(Uncovered)?;
        let other = Half {
            upper: !first.upper,
            d: second.d,
            ..first
        };
        if second != other || first.d == second.d || second.reads(first.d) {
            return Err(Uncovered);
        }
        self.fuse();
        let Half { op, esz, n, .. } = first;
        let to = if first.upper {
            [second.d, first.d]
        } else {
            [first.d, second.d]
        };
        let [t0, t1, t2] = self.vector_scratch();
        let extend = |signed: bool| of(if signed { PMOVSX } else { PMOVZX }, esz).wide();
        let wide = wider(esz);
        match op {
            What::Shift { signed, by } => {
                let from = self.vector_operand(n);
                self.vector1(extend(signed), t0, from);
                if by != 0 {
                    self.vector_shift(of(PSLL, wide).wide_if(true), t0, t0, by);
                }
                self.write_halves_of(Smull, wide, to);
            }
            What::Long(op @ (Saddl | Uaddl | Ssubl | Usubl), m) => {
                let signed = matches!(op, Saddl | Ssubl);
                let (a, b) = (self.vector_operand(n), self.vector_operand(m));
                self.vector1(extend(signed), t0, a);
                self.vector1(extend(signed), t1, b);
                let table = if matches!(op, Saddl | Uaddl) {
                    PADD
                } else {
                    PSUB
                };
                self.asm.vector(of(table, wide).wide(), t0, t0, t1);
                self.write_halves_of(Smull, wide, to);
            }
            What::Long(op @ (Sabdl | Uabdl | Sabal | Uabal), m) => {
                let (min, max) = if matches!(op, Sabdl | Sabal) {
                    (of(PMINS, esz), of(PMAXS, esz))
                } else {
                    (of(PMINU, esz), of(PMAXU, esz))
                };
                let (a, b) = self.vector_either(n, m, t0);
                self.asm.vector(min, t1, a, b);
                self.asm.vector(max, t0, a, b);
                self.asm.vector(of(PSUB, esz), t0, t0, t1);
                self.vector1(extend(false), t0, t0);
                let sum = matches!(op, Sabal | Uabal);
                self.write_halves_of(if sum { Smlal } else { Smull }, wide, to);
            }
            What::Long(op, m) if esz != Size::H => {
                let signed = matches!(op, Smull | Smlal | Smlsl);
                let (a, b) = (self.vector_operand(n), self.vector_operand(m));
                self.vector1(extend(signed), t0, a);
                self.vector1(extend(signed), t1, b);
                // Of S, the lower halves of 64 bits, which is where they are.
                let multiply = match (esz, signed) {
                    (Size::B, _) => VPMULLW,
                    (_, true) => VPMULDQ,
                    (_, false) => VPMULUDQ,
                };
                self.asm.vector(multiply.wide(), t0, t0, t1);
                self.write_halves_of(op, wide, to);
            }
            What::Long(op, m) => self.interleaved(op, esz, to, n, By::Register(m)),
            What::ByLane(op, m, lane) => {
                self.spread_lane(esz, t2, m, lane);
                self.interleaved(op, esz, to, n, By::Lane);
            }
        }
        Ok(())
    }

    /// The registers = the halves of the first scratch register's 256 bits, with what they were as
    /// `op` says.
    fn write_halves_of(&mut self, op: V3LongOp, wide: Size, [low, high]: [V; 2]) {
        let [t0, t1, _] = self.vector_scratch();
        if matches!(op, V3LongOp::Smull | V3LongOp::Umull) {
            let to = self.vector_dest(high, t1);
            self.asm.vector_into(VEXTRACTI128, to, t0, Some(1));
            self.vector_write(high, to);
            return self.vector_write(low, t0);
        }
        // Before the first register changes, as nothing in an upper half outlives that.
        self.asm.vector_into(VEXTRACTI128, t1, t0, Some(1));
        self.write_product(op, wide, high, t1);
        self.write_product(op, wide, low, t0);
    }

    /// The register = `product`, in a scratch register, or its sum or difference with that.
    pub(super) fn write_product(&mut self, op: V3LongOp, wide: Size, d: V, product: Xmm) {
        use V3LongOp::*;
        let [_, _, t2] = self.vector_scratch();
        let to = self.vector_dest(d, product);
        match op {
            Smull | Umull => {}
            Smlal | Umlal => {
                let sum = self.vector_operand(d);
                self.asm.vector(of(PADD, wide), to, product, sum);
            }
            _ => {
                let sum = self.vector_read(d, t2);
                self.asm.vector(of(PSUB, wide), to, sum, product);
            }
        }
        let done = if matches!(op, Smull | Umull) {
            product
        } else {
            to
        };
        self.vector_write(d, done);
    }

    /// Products of H, or of S with a lane, from two multiplications that both halves need.
    fn interleaved(&mut self, op: V3LongOp, esz: Size, [low, high]: [V; 2], n: V, by: By) {
        use V3LongOp::*;
        let [t0, t1, t2] = self.vector_scratch();
        let signed = matches!(op, Smull | Smlal | Smlsl);
        let (a, b) = self.factors(n, by, t0);
        let (to_low, to_high) = if esz == Size::H {
            // The lower halves of the products, and the upper ones.
            let upper = if signed { VPMULHW } else { VPMULHUW };
            self.asm.vector(upper, t1, a, b);
            self.asm.vector(VPMULLW, t0, a, b);
            (VPUNPCKLWD, VPUNPCKHWD)
        } else {
            // The products of elements 0 and 2, and of 1 and 3. `a` is the lane.
            let multiply = if signed { VPMULDQ } else { VPMULUDQ };
            let n = self.vector_read(n, t0);
            self.vector_shift(SRLQ, t1, n, 32);
            self.asm.vector(multiply, t0, a, n);
            self.asm.vector(multiply, t1, t1, a);
            (VPUNPCKLQDQ, VPUNPCKHQDQ)
        };
        let alone = matches!(op, Smull | Umull);
        // The upper halves of all products, in place of one of the results or beside them.
        let uppers = match self.next() {
            Some(Inst::V3 {
                op: V3Op::Uzp2,
                esz: of,
                lanes: Lanes::Full,
                vd,
                vn,
                vm,
            }) if alone && of == esz && vn == low && vm == high => Some(vd),
            _ => None,
        };
        if uppers.is_some() {
            self.fuse();
        }
        if !alone {
            self.asm.vector(to_high, t2, t0, t1);
            self.asm.vector(to_low, t0, t0, t1);
            // The third is for a difference.
            self.asm.vector_copy(t1, t2);
            self.write_product(op, wider(esz), high, t1);
            return self.write_product(op, wider(esz), low, t0);
        }
        if uppers != Some(high) {
            let to = self.vector_dest(high, t2);
            self.asm.vector(to_high, to, t0, t1);
            self.vector_write(high, to);
        }
        if uppers.is_some() && esz == Size::S {
            // The upper halves of 0 and 2 in place of the lower halves of the others.
            self.vector1_imm(VPSHUFD, t2, t0, 0b11_11_01_01);
            self.asm.vector_imm(VPBLENDD, t2, t2, t1, 0b1010);
        }
        if uppers != Some(low) {
            let to = self.vector_dest(low, t0);
            self.asm.vector(to_low, to, t0, t1);
            self.vector_write(low, to);
        }
        if let Some(d) = uppers {
            self.vector_write(d, if esz == Size::S { t2 } else { t1 });
        }
    }
}
