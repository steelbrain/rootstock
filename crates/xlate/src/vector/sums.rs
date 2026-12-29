//! Products of 16 bits that go to the same register, two at a time: `SMULL V0.4S, V1.4H, V8.H[0]` and
//! `SMLSL V0.4S, V2.4H, V8.H[1]` behind it.
//!
//! x86 has no product of 16 bits by 16 that gives 32, but the sum of two of them is one instruction, once
//! the factors of both are side by side. Transforms of pictures and sound and filters are made of such sums, and
//! code for ARM does those for both halves of a register, and often for two results, in one go, in any order.

use a64::{Inst, Lanes, Size, V, V3LongOp};

use crate::asm::Xmm;
use crate::emit::{Done, Emitter, Uncovered};
use crate::vop::*;

use super::multiply::By;
use super::{SRAD, shuffle, splat};

/// How many instructions are taken together at most: two results of two products, in both halves.
const MOST: usize = 8;

/// The second factor: a register, or one lane of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Factor {
    m: V,
    lane: Option<u8>,
}

/// A signed product of 16 bits by 16.
#[derive(Clone, Copy, Debug)]
struct Product {
    op: V3LongOp,
    lanes: Lanes,
    d: V,
    n: V,
    by: Factor,
}

impl Product {
    fn new(inst: &Inst) -> Option<Product> {
        use V3LongOp::{Smlal, Smlsl, Smull};
        match *inst {
            Inst::V3Long {
                op: op @ (Smull | Smlal | Smlsl),
                esz: Size::H,
                lanes,
                vd: d,
                vn: n,
                vm: m,
            } => Some(Product {
                op,
                lanes,
                d,
                n,
                by: Factor { m, lane: None },
            }),
            Inst::VElemLong {
                op: op @ (Smull | Smlal | Smlsl),
                esz: Size::H,
                lanes,
                vd: d,
                vn: n,
                vm: m,
                idx,
            } => Some(Product {
                op,
                lanes,
                d,
                n,
                by: Factor { m, lane: Some(idx) },
            }),
            _ => None,
        }
    }

    fn is_less(self) -> bool {
        self.op == V3LongOp::Smlsl
    }
}

/// What the third scratch register has: these two factors side by side, of one half if one of them is a whole register, and with the
/// bits of the second flipped.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Factors {
    of: [Factor; 2],
    upper: bool,
    flipped: bool,
}

impl Emitter<'_> {
    /// This product and those behind it, if some register gets two of them.
    pub(super) fn sums_of_products(&mut self, inst: &Inst) -> Done {
        let first = Product::new(inst).ok_or(Uncovered)?;
        let mut all = [first; MOST];
        let mut count = 1;
        // Up to where the last register that gets a second one, or a fourth, has got it.
        let mut taken = 0;
        while count < MOST {
            let next = self.ahead(count as u8 - 1);
            let Some(next) = next.and_then(|(inst, _)| Product::new(&inst)) else {
                break;
            };
            let before = &all[..count];
            // They are done in another order: what one of them wrote no other one may read, but for the sum itself.
            if (before.iter()).any(|one| one.d == next.n || one.d == next.by.m) {
                break;
            }
            let same = before.iter().filter(|one| one.d == next.d);
            if let Some(one) = same.clone().next()
                && (next.op == V3LongOp::Smull || one.lanes != next.lanes)
            {
                break;
            }
            if same.count() % 2 == 1 {
                taken = count + 1;
            }
            all[count] = next;
            count += 1;
        }
        if taken == 0 {
            return Err(Uncovered);
        }
        for _ in 1..taken {
            self.fuse();
        }
        let all = &all[..taken];
        let mut has = None;
        for (at, first) in all.iter().enumerate() {
            if all[..at].iter().any(|one| one.d == first.d) {
                continue;
            }
            let mut same = all.iter().filter(|one| one.d == first.d);
            while let Some(&one) = same.next() {
                if let Some(&other) = same.next() {
                    self.sum_of_two(one, other, &mut has);
                } else {
                    self.one_product(one);
                    has = None;
                }
            }
        }
        Ok(())
    }

    fn one_product(
        &mut self,
        Product {
            op,
            lanes,
            d,
            n,
            by,
        }: Product,
    ) {
        let [_, _, t2] = self.vector_scratch();
        let by = if let Some(lane) = by.lane {
            self.spread_lane(Size::H, t2, by.m, lane);
            By::Lane
        } else {
            By::Register(by.m)
        };
        self.multiply_long(op, Size::H, lanes, [d, n], by);
    }

    /// `has`: what the third scratch register has, before and after.
    fn sum_of_two(&mut self, one: Product, other: Product, has: &mut Option<Factors>) {
        let [t0, t1, t2] = self.vector_scratch();
        let upper = one.lanes == Lanes::Full;
        // One that is subtracted alone is the second.
        let [a, b] = if one.is_less() && !other.is_less() {
            [other, one]
        } else {
            [one, other]
        };
        let less = b.is_less() && !a.is_less();
        let wanted = Factors {
            of: [a.by, b.by],
            upper: upper && (a.by.lane.is_none() || b.by.lane.is_none()),
            flipped: less,
        };
        if *has != Some(wanted) {
            self.factors_side_by_side(wanted);
            *has = Some(wanted);
        }
        let interleave = if upper { VPUNPCKHWD } else { VPUNPCKLWD };
        let (low, high) = (self.vector_read(a.n, t0), self.vector_operand(b.n));
        self.asm.vector(interleave, t0, low, high);
        if less {
            // b * -c is b * !c and once more b, and the largest !c is no more than 16 bits have.
            self.vector_shift(SRAD, t1, t0, 16);
        }
        self.asm.vector(VPMADDWD, t0, t0, t2);
        if less {
            self.asm.vector(VPADDD, t0, t0, t1);
        }
        let op = match (one.op, a.is_less()) {
            (V3LongOp::Smull, _) => V3LongOp::Smull,
            (_, false) => V3LongOp::Smlal,
            (_, true) => V3LongOp::Smlsl,
        };
        self.write_product(op, Size::S, one.d, t0);
        if op == V3LongOp::Smlsl {
            // It may have taken the third scratch register.
            *has = None;
        }
    }

    /// The third scratch register = these.
    fn factors_side_by_side(&mut self, wanted: Factors) {
        let [_, t1, t2] = self.vector_scratch();
        let [a, b] = wanted.of;
        match (a.lane, b.lane) {
            (Some(i), Some(j)) if a.m == b.m => {
                if i % 2 == 0 && j == i + 1 {
                    let from = self.vector_operand(a.m);
                    self.vector1_imm(VPSHUFD, t2, from, i / 2 * 0b01_01_01_01);
                } else {
                    let from = self.vector_read(a.m, t2);
                    let mask = shuffle(|at| 2 * if at % 4 < 2 { i } else { j } + at % 2);
                    let mask = self.asm.constant(mask);
                    self.asm.vector(VPSHUFB, t2, from, mask);
                }
            }
            _ => {
                let mut factor = |factor: Factor, scratch: Xmm| match factor.lane {
                    Some(lane) => {
                        self.spread_lane(Size::H, scratch, factor.m, lane);
                        scratch
                    }
                    None => self.vector_read(factor.m, scratch),
                };
                let (a, b) = (factor(a, t2), factor(b, t1));
                let interleave = if wanted.upper { VPUNPCKHWD } else { VPUNPCKLWD };
                self.asm.vector(interleave, t2, a, b);
            }
        }
        if wanted.flipped {
            self.vector_flip(t2, t2.into(), splat(Size::S, 0xffff_0000));
        }
    }
}
