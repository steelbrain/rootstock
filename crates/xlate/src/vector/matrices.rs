//! Products of matrices of bytes that follow each other, on CPUs that multiply unsigned bytes by signed ones alone.
//!
//! SMMLA and USMMLA take two rows of eight bytes from one register and two columns from another. x86 adds four products to a sum, so each
//! of the two is turned round twice, for the first four bytes of the rows and for the others, and a signed factor gets 128 more, which has
//! to come off again. A layer of a neural network has each register of input in as many of them as it has registers of weights, and the
//! other way round. So all of that is done once for each register: those of one side wait in the vCPU, and those of the other side follow
//! in registers. What holds a Zen 4 up is memory: it does two loads or stores of vectors a cycle, so a product has no more than two.

use core::mem::offset_of;

use a64::{Inst, V, V3Op};
use state::Cpu;

use crate::asm::{Mem, Vop};
use crate::emit::Emitter;
use crate::memory::above;
use crate::vop::*;

/// How many are taken together at most.
const MOST: usize = 32;
/// The upper bit of each byte.
const HALF: u128 = u128::from_ne_bytes([0x80; 16]);

/// So many registers of one side can wait in the vCPU, each in both orders and with what has to come off. If something has to, one register
/// has it for two of them.
const WAIT: usize = 4;
const WAIT_SIGNED: usize = 2;
const PARTS: usize = 3;

/// What `VPSHUFD` takes for the first four bytes of the rows and for the others, so that each row meets each column, in the order of the results.
const ROWS: [u8; 2] = [0b10_10_00_00, 0b11_11_01_01];
const COLUMNS: [u8; 2] = [0b10_00_10_00, 0b11_01_11_01];

/// `d` += `n` times `m`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Product {
    signed: bool,
    d: V,
    n: V,
    m: V,
}

impl Product {
    fn new(inst: &Inst) -> Option<Product> {
        let Inst::V3 { op, vd, vn, vm, .. } = *inst else {
            return None;
        };
        let signed = match op {
            V3Op::Smmla => true,
            V3Op::Usmmla => false,
            _ => return None,
        };
        Some(Product {
            signed,
            d: vd,
            n: vn,
            m: vm,
        })
    }
}

/// Different registers, in the order in which they came.
#[derive(Clone, Copy)]
struct Kinds {
    all: [V; MOST],
    count: usize,
}

impl Kinds {
    const NONE: Kinds = Kinds {
        all: [V(0); MOST],
        count: 0,
    };

    fn add(&mut self, one: V) {
        if !self.all().contains(&one) {
            self.all[self.count] = one;
            self.count += 1;
        }
    }

    fn all(&self) -> &[V] {
        &self.all[..self.count]
    }
}

/// Where one that waits is: in both orders, and what has to come off.
fn waiting(one: usize, part: usize) -> Mem {
    let at = |field: usize, n: usize| above(Mem::state(field), 16 * n as i32);
    if one + 1 < WAIT {
        at(offset_of!(Cpu, rounds), PARTS * one + part)
    } else {
        at(offset_of!(Cpu, scratch), part)
    }
}

const _: () = {
    assert!(16 * PARTS * (WAIT - 1) <= 8 * Cpu::RESET.rounds.len());
    assert!(16 * PARTS <= 8 * Cpu::RESET.scratch.len());
};

/// How many instructions of x86 it is if so many registers wait.
fn cost(signed: bool, wait: usize, others: usize, count: usize) -> usize {
    match (signed, wait) {
        (true, 1) => 8 + 3 * others + 3 * count,
        (true, _) => 14 + 3 * others + 4 * count,
        (false, _) => 4 * wait + 2 * others + 2 * count,
    }
}

impl Emitter<'_> {
    /// This SMMLA or USMMLA and those behind it, by `add`, which is `VPDPBUSD`. False, and nothing is done, if it is another
    /// instruction or better done alone.
    pub(super) fn matrices(&mut self, add: Vop, inst: &Inst) -> bool {
        let Some(first) = Product::new(inst) else {
            return false;
        };
        let signed = first.signed;
        let mut all = [first; MOST];
        let mut count = 0;
        let (mut rows, mut columns) = (Kinds::NONE, Kinds::NONE);
        // They are done in another order, so none may take what another has made.
        let (mut sums, mut factors) = (0_u32, 0_u32);
        let mut next = Some(first);
        while let Some(product) = next {
            sums |= 1 << product.d.0;
            factors |= 1 << product.n.0 | 1 << product.m.0;
            let (mut n, mut m) = (rows, columns);
            n.add(product.n);
            m.add(product.m);
            let has_room = if signed {
                m.count.min(n.count) <= WAIT_SIGNED
            } else {
                m.count <= WAIT
            };
            if sums & factors != 0 || !has_room {
                break;
            }
            (rows, columns) = (n, m);
            all[count] = product;
            count += 1;
            next = (count < MOST)
                .then(|| self.ahead(count as u8 - 1))
                .flatten()
                .and_then(|(inst, _)| Product::new(&inst))
                .filter(|product| product.signed == signed);
        }
        // The side with fewer registers waits. An unsigned factor has to be in a register.
        let by_rows = signed && rows.count <= columns.count;
        let (wait, others, orders) = if by_rows {
            (rows, columns, [ROWS, COLUMNS])
        } else {
            (columns, rows, [COLUMNS, ROWS])
        };
        let alone = count * if signed { 13 } else { 9 };
        if count < 2 || cost(signed, wait.count, others.count, count) > alone {
            return false;
        }
        for _ in 1..count {
            self.fuse();
        }
        let all = &all[..count];
        let [t0, t1, t2] = self.vector_scratch();
        if signed {
            self.vector_set(t2, HALF);
            self.vector_set(t0, 0);
        }
        for (one, &register) in wait.all().iter().enumerate() {
            let from = self.vector_operand(register);
            for (part, order) in orders[0].into_iter().enumerate() {
                self.vector1_imm(VPSHUFD, t1, from, order);
                self.asm.vector_store_all(waiting(one, part), t1);
                if signed && wait.count == 1 {
                    self.asm.vector(add, t0, t2, t1);
                }
            }
        }
        // What has to come off, 128 times the sum of each row or column, is in the first scratch register, unless that is needed for a sum.
        // Of two registers it is in the two halves, and each product takes its own.
        let is_kept = all
            .iter()
            .all(|product| self.vector_home(product.d).is_some());
        let mut picks = [None; WAIT_SIGNED];
        if signed {
            if let &[first, second] = wait.all() {
                self.add_both(add, first, second);
                picks = if by_rows {
                    [0b01_01_00_00, 0b11_11_10_10].map(Some)
                } else {
                    [0b01_00_01_00, 0b11_10_11_10].map(Some)
                };
            }
            for (one, pick) in (0..wait.count).zip(picks).filter(|_| !is_kept) {
                let pick = pick.unwrap_or(0b11_10_01_00);
                self.vector1_imm(VPSHUFD, t1, t0, pick);
                self.asm.vector_store_all(waiting(one, 2), t1);
            }
        }
        for &other in others.all() {
            let mut from = self.vector_operand(other);
            if signed {
                self.vector_flip(t1, from, HALF);
                from = t1.into();
            }
            self.vector1_imm(VPSHUFD, t2, from, orders[1][1]);
            self.vector1_imm(VPSHUFD, t1, from, orders[1][0]);
            let its = || {
                all.iter().filter_map(|product| {
                    let (one, its) = if by_rows {
                        (product.n, product.m)
                    } else {
                        (product.m, product.n)
                    };
                    let one = wait.all().iter().position(|&known| known == one)?;
                    (its == other).then_some((product.d, one))
                })
            };
            for (d, one) in its() {
                let to = self.vector_read(d, t0);
                self.asm.vector(add, to, t1, waiting(one, 0));
                self.asm.vector(add, to, t2, waiting(one, 1));
                if signed && !is_kept {
                    self.asm.vector(VPSUBD, to, to, waiting(one, 2));
                }
                self.vector_write(d, to);
            }
            // The factors aren't needed any more, so there is a register for the part that one of them needs.
            for (d, one) in its().filter(|_| signed && is_kept) {
                let mut off = t0;
                if let Some(pick) = picks[one] {
                    self.vector1_imm(VPSHUFD, t1, t0, pick);
                    off = t1;
                }
                let to = self.vector_read(d, t2);
                self.asm.vector(VPSUBD, to, to, off);
                self.vector_write(d, to);
            }
        }
        true
    }

    /// The first scratch register += the rows, or columns, of two registers times the third scratch register.
    fn add_both(&mut self, add: Vop, first: V, second: V) {
        let [t0, t1, t2] = self.vector_scratch();
        // The first four bytes of each, and then the others.
        for order in [0b10_00_10_00, 0b11_01_11_01] {
            let first = self.vector_read(first, t1);
            let second = self.vector_operand(second);
            self.asm.vector_imm(VSHUFPS, t1, first, second, order);
            self.asm.vector(add, t0, t2, t1);
        }
    }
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

    /// Two registers of input times four of weights, as the libraries for neural networks have it.
    #[test]
    fn factors_are_turned_round_once_for_all_products_that_have_them() {
        // SMMLA and USMMLA.
        for op in [0x4e80_a400, 0x4e80_ac00] {
            let sums = [16, 5, 18, 19, 20, 21, 6, 7];
            let of = |(at, sum): (usize, u32)| {
                let (input, weights) = (1 + at as u32 / 4, 10 + at as u32 % 4);
                op | weights << 16 | input << 5 | sum
            };
            let words: Vec<u32> = (0..).zip(sums).map(of).collect();
            for features in [Features::VNNI, Features::AVX512] {
                let alone = length(&words[..1], features);
                let together = length(&words, features);
                assert!(together < 7 * alone, "{together} and {alone} bytes");
            }
        }
    }
}
