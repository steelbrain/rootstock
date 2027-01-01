//! All rounds of a block of SHA-512 at once: what [`rounds`](super::rounds) has found.
//!
//! A CPU with instructions for SHA-512 has the state in two vector registers of 256 bits through all rounds, and makes four
//! words at a time. ARM's instructions one by one have it turned around for every two rounds.
//!
//! Others do the rounds in general registers. A CPU rotates one of those without a copy, and a vector register so only with
//! AVX-512, and with two of its units. It takes a little over half the time of ARM's instructions one by one. The words of later
//! rounds are made in vector registers, two at a time.
//!
//! It is one instruction to everybody else. Nothing that the ARM side can see changes before the last access to its memory
//! and the last round, so an interrupt or a fault before that finds the state in front of all rounds, and they start again: a
//! block takes less than 0.2 us. Then every register that the rounds write gets what it has behind them, those too that
//! nobody reads any more.
//!
//! This is a hot path.

use core::mem::offset_of;

use a64::{Size, V};
use state::Cpu;

use crate::asm::{Alu, Cc, Gpr, Mem, RAX, RDX, Rm, Width, Xmm};
use crate::emit::Emitter;
use crate::memory::above;
use crate::vop::*;

use super::rounds::{Half, Rounds};

/// Where the state is, from A to H in the first round and behind the last.
const STATE: [Gpr; 8] = [
    Gpr(8),
    Gpr(9),
    Gpr(10),
    Gpr(3),
    Gpr(6),
    Gpr(7),
    Gpr(12),
    Gpr(13),
];
/// Where B and C differ in the first round, and where the next constants are.
const DIFFER: Gpr = Gpr(14);
const NEXT: Gpr = Gpr(15);

/// The bytes of the constants of 16 rounds, and of all that are read here.
const TURN: i32 = 128;
const ALL: i32 = 4 * TURN;

/// The sum of the round's word with its constant, for the next 16 rounds.
fn sum(round: usize) -> Mem {
    above(Mem::state(offset_of!(Cpu, rounds)), 8 * (round as i32 % 16))
}

/// Where the constants end.
fn end() -> Mem {
    above(Mem::state(offset_of!(Cpu, rounds)), 8 * 16)
}

/// Where A or E of a round before the last four is, which is one of 72 to 75: as x86's instruction leaves those of two rounds.
fn earlier(e: bool, round: i32) -> Mem {
    let word = 4 * ((round - 72) / 2) + 2 * i32::from(!e) + round % 2;
    above(Mem::state(offset_of!(Cpu, scratch)), 8 * word)
}

impl Emitter<'_> {
    pub(crate) fn all_rounds(&mut self, all: &Rounds) {
        // Their registers have numbers below 16.
        let has_own = self.plan.features.has(state::Features::SHA512) && !self.avx512();
        let mut registers = [NEXT; 10];
        registers[..8].copy_from_slice(&STATE);
        if !has_own {
            registers[9] = DIFFER;
        }
        let homes = all.words.map(|v| self.vector_home(v));
        self.displace_with(&registers, &all.words);
        for _ in all.behind_first() {
            self.fuse();
        }
        let [t0, ..] = self.vector_scratch();
        // The words are worked on in their homes, which are free now. `can_be_together` has asked for them.
        let words = homes.map(|home| home.unwrap_or(t0));

        let base = self.read(all.base, NEXT);
        self.asm.lea(Width::B64, NEXT, Mem::at(base, all.constants));
        self.asm.lea(Width::B64, RAX, Mem::at(NEXT, ALL));
        self.asm.store(Width::B64, end(), RAX);
        if has_own {
            self.by_their_instructions(all, words);
        } else {
            self.in_general_registers(all, words);
        }

        // Nothing of the ARM side has changed so far.
        for &v in &all.words {
            self.vector_came_home(v);
        }
        for (v, &halves) in (0..).map(V).zip(&all.to) {
            if all.written >> v.0 & 1 != 0 && !all.words.contains(&v) {
                self.make(v, halves, words);
            }
        }
        let (sub, by) = (all.moved < 0, all.moved.abs());
        self.add_constant(Width::B64, sub, false, all.base, all.base, by);
        self.put_back();
    }

    /// The rounds by x86's instruction for two of them.
    fn by_their_instructions(&mut self, all: &Rounds, homes: [Xmm; 8]) {
        let [t0, t1, t2] = self.vector_scratch();
        for &[low, high] in homes.as_chunks().0 {
            self.asm.vector_imm(VINSERTI128, low, low, high, 1);
        }
        // The other four homes are free now.
        let [w0, s0, w1, s1, w2, _, w3, _] = homes;
        let (words, mut state) = ([w0, w1, w2, w3], [s0, s1]);
        // Of four letters the last is lowest.
        let [a, b, c, d, e, f, g, h] = all.state;
        for (to, [low, high]) in state.into_iter().zip([[[f, e], [b, a]], [[h, g], [d, c]]]) {
            self.two_halves(to, low, t2);
            self.two_halves(t1, high, t2);
            self.asm.vector_imm(VINSERTI128, to, to, t1, 1);
        }
        for &sums in &all.sums {
            let sums = self.vector_read(sums, t0);
            self.two_rounds(&mut state, sums);
        }

        let start = self.asm.position();
        for four in 0..4 {
            let word = |n: usize| words[(four + n) % 4];
            let to = word(0);
            self.vector1(VSHA512MSG1, to, word(1));
            // The words 9 to 12.
            self.asm
                .vector_imm(VPBLENDD.wide(), t0, word(2), word(3), 0b11);
            self.vector1_imm(VPERMQ, t0, t0, 0b00_11_10_01);
            self.asm.vector(VPADDQ.wide(), to, to, t0);
            self.vector1(VSHA512MSG2, to, word(3));
            let constants = Mem::at(NEXT, 32 * four as i32);
            self.asm.vector(VPADDQ.wide(), t0, to, constants);
            let store = VMOVDQU_STORE.wide();
            self.asm.vector_store(store, sum(4 * four), t0);
            for upper in [false, true] {
                if upper {
                    self.asm.vector_into(VEXTRACTI128, t0, t0, Some(1));
                }
                self.two_rounds(&mut state, t0);
                // In the last turn these are the rounds 72 to 75.
                if four == 2 {
                    let to = earlier(true, 72 + 2 * i32::from(upper));
                    self.asm.vector_store(store, to, state[0]);
                }
            }
        }
        self.next_turn(start);

        let [a, b, c, d, e, f, g, h] = STATE;
        for (from, [a, b, e, f]) in state.into_iter().zip([[a, b, e, f], [c, d, g, h]]) {
            self.asm.low_half(f, from);
            self.asm.high_half(e, from);
            self.asm.vector_into(VEXTRACTI128, t0, from, Some(1));
            self.asm.low_half(b, t0);
            self.asm.high_half(a, t0);
        }
        for (from, to) in words.into_iter().zip([1, 3, 5, 7].map(|n| homes[n])) {
            self.asm.vector_into(VEXTRACTI128, to, from, Some(1));
        }
    }

    /// Two rounds, whose sums are the lower half of `sums`. `state` has A, B, E and F, and then C, D, G and H. The old one of those
    /// is the new one of these.
    fn two_rounds(&mut self, state: &mut [Xmm; 2], sums: Xmm) {
        let [new, old] = *state;
        self.asm.vector(VSHA512RNDS2, old, new, sums);
        *state = [old, new];
    }

    /// The next 16 rounds, if there are any.
    fn next_turn(&mut self, start: u32) {
        self.asm.alu_imm(Width::B64, Alu::Add, NEXT, TURN);
        self.asm.alu(Width::B64, Alu::Cmp, NEXT, end());
        let again = self.asm.jump_if(Cc::Ne);
        self.asm.aim(again, start);
    }

    /// `to` = two halves of vector registers. Changes `scratch`.
    fn two_halves(&mut self, to: Xmm, [low, high]: [u8; 2], scratch: Xmm) {
        let from_low = self.vector_read(V(low / 2), to);
        let from_high = if low / 2 == high / 2 {
            from_low
        } else {
            self.vector_read(V(high / 2), scratch)
        };
        self.shuffle_halves(to, [from_low, from_high], [low, high]);
    }

    /// `to` = the upper half of each register whose number is odd, and else the lower one.
    fn shuffle_halves(&mut self, to: Xmm, from: [Xmm; 2], numbers: [u8; 2]) {
        // Each half is two of the instruction's four parts.
        let [low, high] = numbers.map(|n| if n % 2 == 0 { 0b0100 } else { 0b1110 });
        self.asm
            .vector_imm(VSHUFPS, to, from[0], from[1], low | high << 4);
    }

    /// The rounds one by one.
    fn in_general_registers(&mut self, all: &Rounds, words: [Xmm; 8]) {
        let [t0, ..] = self.vector_scratch();
        let mut state = STATE;
        for (n, &sums) in all.sums.iter().enumerate() {
            let sums = self.vector_read(sums, t0);
            self.asm.vector_store_all(sum(2 * n), sums);
        }
        for (&half, register) in all.state.iter().zip(state) {
            self.half_to(register, half);
        }
        let [_, b, c, ..] = state;
        let mut differ = [DIFFER, RDX];
        self.asm.mov(Width::B64, DIFFER, b);
        self.asm.alu(Width::B64, Alu::Xor, DIFFER, c);

        let start = self.asm.position();
        for pair in 0..8 {
            for round in [2 * pair, 2 * pair + 1] {
                self.round_of_sha2(Width::B64, &mut state, &mut differ, sum(round));
            }
            self.next_words(words, pair);
            let constants = Mem::at(NEXT, 16 * pair as i32);
            self.asm.vector(VPADDQ, t0, words[pair], constants);
            self.asm.vector_store_all(sum(2 * pair), t0);
        }
        self.next_turn(start);
        for round in 64..80 {
            self.round_of_sha2(Width::B64, &mut state, &mut differ, sum(round));
            if (72..76).contains(&round) {
                let [a, .., e, _, _, _] = state;
                for (is_e, register) in [(false, a), (true, e)] {
                    let to = earlier(is_e, round as i32);
                    self.asm.store(Width::B64, to, register);
                }
            }
        }
    }

    /// `to` = a half of a vector register.
    fn half_to(&mut self, to: Gpr, half: u8) {
        let (v, high) = (V(half / 2), half % 2 != 0);
        match self.vector_home(v) {
            Some(home) if high => self.asm.high_half(to, home),
            Some(home) => self.asm.low_half(to, home),
            None => {
                let slot = above(Self::vector_slot(v), 8 * i32::from(high));
                self.asm.mov(Width::B64, to, slot);
            }
        }
    }

    /// The first two of the last 16 words give way to the next two.
    fn next_words(&mut self, words: [Xmm; 8], pair: usize) {
        let [t0, t1, _] = self.vector_scratch();
        let word = |n: usize| words[(pair + n) % 8];
        let to = word(0);
        self.asm.vector_imm(VPALIGNR, t0, word(1), to, 8);
        self.sigma(Size::D, [1, 8, 7]);
        self.asm.vector(VPADDQ, to, to, t1);
        self.asm.vector_imm(VPALIGNR, t0, word(5), word(4), 8);
        self.asm.vector(VPADDQ, to, to, t0);
        self.asm.vector_copy(t0, word(7));
        self.sigma(Size::D, [19, 61, 6]);
        self.asm.vector(VPADDQ, to, to, t1);
    }

    /// The register = what the last rounds have left. `words` has the last 16.
    fn make(&mut self, v: V, halves: [Half; 2], words: [Xmm; 8]) {
        let [t0, ..] = self.vector_scratch();
        let to = self.vector_dest(v, t0);
        if let [Half::Word(a), Half::Word(b)] = halves {
            let from = |n: u8| words[usize::from(n) % 16 / 2];
            self.shuffle_halves(to, [from(a), from(b)], [a, b]);
        } else {
            let [low, high] = halves;
            let low = self.left_by_rounds(low);
            self.asm.low_from(to, low);
            let high = self.left_by_rounds(high);
            self.asm.insert_high(to, high);
        }
        self.vector_write(v, to);
    }

    /// Where a half is that is no word. Changes `rax`.
    fn left_by_rounds(&mut self, half: Half) -> Rm {
        let state = |e: bool, round: i32| match round {
            76.. => Rm::Reg(STATE[usize::from(e) * 4 + (79 - round) as usize]),
            _ => Rm::Mem(earlier(e, round)),
        };
        match half {
            Half::Sum(n) => Rm::Mem(sum(n.into())),
            Half::A(n) => state(false, n.into()),
            Half::E(n) => state(true, n.into()),
            // What went to E without D, which was A four rounds before.
            Half::First(n) => {
                let round = i32::from(n);
                self.asm.mov(Width::B64, RAX, state(true, round));
                let d = state(false, round - 4);
                self.asm.alu(Width::B64, Alu::Sub, RAX, d);
                Rm::Reg(RAX)
            }
            Half::Word(_)
            | Half::Old(_)
            | Half::Olds(..)
            | Half::Begun(_)
            | Half::Constant(_)
            | Half::Fed(_) => {
                debug_assert!(
                    false,
                    "no rounds are found that leave {half:?} beside another"
                );
                Rm::Reg(RAX)
            }
        }
    }
}
