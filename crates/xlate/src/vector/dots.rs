//! Sums of products of bytes that follow each other, on CPUs that multiply unsigned bytes by signed ones alone.
//!
//! There SDOT adds 128 to each byte of a factor, and 128 times the other factor's bytes have to come off again; UDOT takes 128 off, and they
//! have to come back. Both are the same for all that have that factor. A layer of a neural network goes by four or more sums at once, each with two
//! registers of weights, and all products with one element of its input have the same second factor. So each is made once for all of them,
//! and as their sums are different registers, none waits for another.

use a64::{Inst, Lanes, Size, V, V3Op};

use crate::asm::{Vm, Vop, Xmm};
use crate::emit::Emitter;
use crate::vop::*;

/// How many are taken together at most.
const MOST: usize = 32;
/// The upper bit of each byte.
const HALF: u128 = u128::from_ne_bytes([0x80; 16]);
/// For so many first factors there is room in the vCPU.
const FIRST: usize = 4;

/// A product into the sum itself is an instruction less, but then the next one waits for 5 or 6 cycles, and not for 1. In that time so many
/// are done by the CPUs that have the instruction, so only a loop with as many for each sum has nothing to wait for.
const WIDE: usize = 8;

/// `d` += the sums of four products of `n` and `m`, or of `n` and one element of `m`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dot {
    signed: bool,
    d: V,
    n: V,
    by: (V, Option<u8>),
}

impl Dot {
    fn new(inst: &Inst) -> Option<Dot> {
        let (op, d, n, by) = match *inst {
            Inst::V3 {
                op,
                lanes: Lanes::Full,
                vd,
                vn,
                vm,
                ..
            } => (op, vd, vn, (vm, None)),
            Inst::VElem {
                op,
                lanes: Lanes::Full,
                vd,
                vn,
                vm,
                idx,
                ..
            } => (op, vd, vn, (vm, Some(idx))),
            _ => return None,
        };
        let signed = match op {
            V3Op::Sdot => true,
            V3Op::Udot => false,
            _ => return None,
        };
        Some(Dot { signed, d, n, by })
    }
}

impl Emitter<'_> {
    /// This SDOT or UDOT and those behind it, by `add`, which is `VPDPBUSD`. False, and nothing is done, if it is another
    /// instruction or better done alone.
    pub(super) fn dots(&mut self, add: Vop, inst: &Inst) -> bool {
        let Some(first) = Dot::new(inst) else {
            return false;
        };
        let mut all = [first; MOST];
        let mut count = 1;
        let mut firsts = [(first.n, 1_usize); FIRST];
        let mut kinds = 1;
        // They are done in another order, so none may take what another has made.
        let (mut sums, mut factors) = (0_u32, 0_u32);
        let mut note = |dot: &Dot| {
            sums |= 1 << dot.d.0;
            factors |= 1 << dot.n.0 | 1 << dot.by.0.0;
            sums & factors == 0
        };
        if !note(&first) {
            return false;
        }
        while count < MOST
            && let Some((next, _)) = self.ahead(count as u8 - 1)
            && let Some(dot) = Dot::new(&next)
            && dot.signed == first.signed
            && note(&dot)
        {
            if let Some((_, uses)) = firsts[..kinds].iter_mut().find(|(n, _)| *n == dot.n) {
                *uses += 1;
            } else if kinds < FIRST {
                firsts[kinds] = (dot.n, 1);
                kinds += 1;
            } else {
                break;
            }
            all[count] = dot;
            count += 1;
        }
        if count == 1 && !first.signed {
            // Alone it is as well off with 64 times the first factor twice.
            return false;
        }
        for _ in 1..count {
            self.fuse();
        }
        let (all, firsts) = (&all[..count], &firsts[..kinds]);
        let [t0, t1, _] = self.vector_scratch();
        let mut half = Half { is_there: false };
        for (at, &(n, _)) in (0..).zip(firsts).filter(|(_, (_, uses))| *uses > 1) {
            self.excess(add, first.signed, n, t1, &mut half);
            self.vector_set(t0, 0);
            self.asm.vector(VPSUBD, t0, t0, t1);
            self.asm.vector_store_all(Self::waiting(at), t0);
        }
        let turns = |d: V| all.iter().filter(|dot| dot.d == d).count();
        let mut done = 0_u32;
        for (from, one) in all.iter().enumerate() {
            if done >> from & 1 != 0 {
                continue;
            }
            let same = |dot: &Dot| dot.by == one.by;
            let mut left = all[from..].iter().filter(|dot| same(dot)).count();
            let mut has_factor = false;
            for (at, &dot) in all.iter().enumerate().skip(from) {
                if !same(&dot) {
                    continue;
                }
                done |= 1 << at;
                left -= 1;
                if !has_factor {
                    self.other_sign(dot.by, &mut half);
                    has_factor = true;
                }
                let place = firsts.iter().position(|(n, _)| *n == dot.n);
                let shared = place.filter(|&place| firsts[place].1 > 1);
                let home = self.vector_home(dot.d);
                if let Some(shared) = shared.map(|place| Self::waiting(place as u8)) {
                    if let Some(home) = home
                        && count >= WIDE * turns(dot.d)
                    {
                        self.add_products(add, home, dot, &mut half);
                        self.asm.vector(VPADDD, home, home, shared);
                        self.vector_write(dot.d, home);
                        continue;
                    }
                    self.asm.vector_load(t0, shared);
                    self.add_products(add, t0, dot, &mut half);
                } else if let Some(home) = home
                    && left > 0
                {
                    self.excess(add, dot.signed, dot.n, t0, &mut half);
                    self.asm.vector(VPSUBD, home, home, t0);
                    self.vector_set(t0, 0);
                    self.add_products(add, t0, dot, &mut half);
                } else {
                    self.vector_set(t0, 0);
                    self.add_products(add, t0, dot, &mut half);
                    self.excess(add, dot.signed, dot.n, t1, &mut half);
                    self.asm.vector(VPSUBD, t0, t0, t1);
                    has_factor = false;
                }
                let to = self.vector_dest(dot.d, t0);
                let sum = self.vector_operand(dot.d);
                self.asm.vector(VPADDD, to, t0, sum);
                self.vector_write(dot.d, to);
            }
        }
        true
    }

    /// The third scratch register, or the constant in memory if it has something else: the upper bit of each byte, which is 128 or -128.
    fn half(&mut self, half: &Half) -> Vm {
        let [_, _, t2] = self.vector_scratch();
        if half.is_there {
            t2.into()
        } else {
            self.asm.constant(HALF)
        }
    }

    /// The same, in the register.
    fn half_there(&mut self, half: &mut Half) -> Xmm {
        let [_, _, t2] = self.vector_scratch();
        if !half.is_there {
            self.vector_set(t2, HALF);
            half.is_there = true;
        }
        t2
    }

    /// `n`, in a register, which may be the one of [`Half`].
    fn as_first_factor(&mut self, n: V, half: &mut Half) -> Xmm {
        let [_, _, t2] = self.vector_scratch();
        if self.vector_home(n).is_none() {
            half.is_there = false;
        }
        self.vector_read(n, t2)
    }

    /// `to` = by how much the products of `n` and of what [`Emitter::other_sign`] leaves are too large.
    fn excess(&mut self, add: Vop, signed: bool, n: V, to: Xmm, half: &mut Half) {
        self.vector_set(to, 0);
        if signed {
            let by = self.half_there(half);
            let n = self.vector_operand(n);
            self.asm.vector(add, to, by, n);
        } else {
            let n = self.as_first_factor(n, half);
            let by = self.half(half);
            self.asm.vector(add, to, n, by);
        }
    }

    /// The second scratch register = the second factor with the upper bit of each byte changed: 128 more if it is signed, or less.
    fn other_sign(&mut self, (m, lane): (V, Option<u8>), half: &mut Half) {
        let [_, t1, _] = self.vector_scratch();
        let from = if let Some(lane) = lane {
            self.spread_lane(Size::S, t1, m, lane);
            t1
        } else {
            self.vector_read(m, t1)
        };
        let by = self.half_there(half);
        self.asm.vector(VPXOR, t1, from, by);
    }

    /// `to` += the products of `n` and of what [`Emitter::other_sign`] has left.
    fn add_products(&mut self, add: Vop, to: Xmm, dot: Dot, half: &mut Half) {
        let [_, t1, _] = self.vector_scratch();
        if dot.signed {
            let n = self.vector_operand(dot.n);
            self.asm.vector(add, to, t1, n);
        } else {
            let n = self.as_first_factor(dot.n, half);
            self.asm.vector(add, to, n, t1);
        }
    }
}

/// Whether the third scratch register has [`HALF`], which is asked for again and again: loading it each time held the CPU up.
struct Half {
    is_there: bool,
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use state::{Features, Plan};
    use unit::{Ctx, NoPeek, Unit, Words};

    use crate::{Request, translate};

    /// How many bytes of code these words have, with their constants and all.
    fn length(words: &[u32], features: Features) -> usize {
        let mut unit = Unit::default();
        let request = Request {
            words,
            entry: 0,
            ctx: Ctx::default(),
            tagged: &[],
            ends: &Words::NONE,
            splits: &Words::NONE,
            plan: &Plan::new(features),
            limit: words.len() as u32,
        };
        translate(&request, &mut NoPeek, &mut unit);
        unit.code.len()
    }

    /// Four rows of input times two registers of weights, as the libraries for neural networks have it.
    #[test]
    fn what_changes_the_sign_is_made_once_for_all_sums_that_need_it() {
        for op in [0x4f80_e000, 0x6f80_e000] {
            // SDOT or UDOT of eight registers, by V12 or V13 and the first element of V1 to V4.
            let sums = [16, 5, 18, 19, 20, 21, 6, 7];
            let of = |(at, sum): (usize, u32)| {
                let (weights, input) = (at as u32 % 2, [2, 3, 4, 1][at / 2]);
                op | input << 16 | (weights + 12) << 5 | sum
            };
            let words: Vec<u32> = (0..).zip(sums).map(of).collect();
            for features in [Features::VNNI, Features::AVX512] {
                let alone = length(&words[..1], features);
                let together = length(&words, features);
                assert!(together < 5 * alone, "{together} and {alone} bytes");
            }
        }
    }
}
