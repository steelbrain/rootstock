//! AES, SHA-1, SHA-2, SHA-3 and the products of polynomials.
//!
//! x86's instructions for AES and SHA do the same steps as ARM's, but cut elsewhere, and SHA's have the
//! words in another order. Where the host has none for SHA, the rounds of SHA-1 and SHA-256 are done in
//! general registers, whose rotations leave their source alone; those of SHA-512 in vector registers.

use a64::{Crypto2Op, Crypto3Op, Crypto4Op, Inst, Lanes, Size, V, V3LongOp, V3Op};

use crate::asm::{Alu, Gpr, Mem, RAX, RCX, RDX, Rm, Shift, Vm, Width, Xmm};
use crate::emit::{Done, Emitter, Uncovered};
use crate::memory::above;
use crate::vop::*;

use super::{
    ByImmediate, PSLL, PSRL, SLLD, SLLDQ, SLLQ, SRLD, SRLDQ, SRLQ, Spread, of, shuffle, splat,
};

const RORD: ByImmediate = ByImmediate(VPRORD_0, 0);
const RORQ: ByImmediate = ByImmediate(VPRORQ_0, 0);
const ROLD: ByImmediate = ByImmediate(VPROLD_1, 1);
const ROLQ: ByImmediate = ByImmediate(VPROLQ_1, 1);

/// SHA's instructions: the map, and the opcode in it.
type Sha = (u8, u8);
const SHA1RNDS4: Sha = (0x3a, 0xcc);
const SHA1NEXTE: Sha = (0x38, 0xc8);
const SHA1MSG2: Sha = (0x38, 0xca);
/// It reads `xmm0` too.
const SHA256RNDS2: Sha = (0x38, 0xcb);
const SHA256MSG1: Sha = (0x38, 0xcc);
const SHA256MSG2: Sha = (0x38, 0xcd);

/// From abcd and efgh to CDGH and to ABEF, for `VSHUFPS`, and from ABEF and CDGH to abcd and to efgh.
const FIRST: u8 = 0b10_11_10_11;
const SECOND: u8 = 0b00_01_00_01;
/// The words in the other order, for `VPSHUFD`.
const BACKWARDS: u8 = 0b00_01_10_11;
/// `a ^ b ^ c`, for `VPTERNLOGQ`.
const XOR3: u8 = 0b1001_0110;
/// `b ? a : c`, `b ? c : a`, and what most of them have.
const CHOOSE: u8 = 0b1110_0010;
const CHOOSE_FIRST: u8 = 0b1011_1000;
const MOST: u8 = 0b1110_1000;
/// The lower half twice, and the halves in the other order, for `VPSHUFD`.
const TWICE_LOWER: u8 = 0b01_00_01_00;
const SWAPPED: u8 = 0b01_00_11_10;

/// Where the rounds of SHA-256 and SHA-1 have their state, and SHA-256's one value more, beside the general scratch registers. The
/// first are those that hold an ARM register least often.
const ROUNDS_IN: [Gpr; 9] = [
    Gpr(8),
    Gpr(9),
    Gpr(10),
    Gpr(3),
    Gpr(6),
    Gpr(7),
    Gpr(12),
    Gpr(13),
    Gpr(14),
];
/// The same where some registers have what is added to addresses.
const WIDE_ROUNDS_IN: [Gpr; 9] = [
    Gpr(8),
    Gpr(3),
    Gpr(6),
    Gpr(7),
    Gpr(11),
    Gpr(12),
    Gpr(13),
    Gpr(14),
    Gpr(15),
];

/// SHA512H and SHA512H2 for the same rounds.
struct Pair {
    /// Both rounds' words and what is added with them, which gives way to the result of SHA512H2; F and G; D and E; C; A and B.
    from: [V; 5],
    /// Where the result of SHA512H goes, and what is added to it there.
    sum: (V, Option<V>),
    /// What else stands between them, to be emitted behind both.
    others: [Option<Inst>; 4],
    /// The homes of two other registers, which these are to have again in the end.
    borrowed: [Xmm; 2],
}

/// All registers that one of [`Pair::others`] names, the one that it writes first.
fn touched(inst: &Inst) -> [Option<V>; 3] {
    match *inst {
        Inst::Crypto2 { vd, vn, .. } => [Some(vd), Some(vn), None],
        Inst::Crypto3 { vd, vn, vm, .. } | Inst::VExt { vd, vn, vm, .. } => {
            [Some(vd), Some(vn), Some(vm)]
        }
        _ => [None; 3],
    }
}

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn vector_hashes(&mut self, inst: &Inst) -> Done {
        let [t0, ..] = self.vector_scratch();
        match *inst {
            Inst::Crypto2 { op, vd, vn } => return self.hash_of_two(op, vd, vn),
            Inst::Crypto3 { op, vd, vn, vm } => return self.hash_of_three(op, [vd, vn, vm]),
            Inst::Crypto4 {
                op: op @ (Crypto4Op::Eor3 | Crypto4Op::Bcax),
                vd,
                vn,
                vm,
                va,
            } => {
                let to = self.vector_dest(vd, t0);
                let last = if op == Crypto4Op::Eor3 {
                    let (a, b) = self.vector_either(vn, vm, t0);
                    self.asm.vector(VPXOR, t0, a, b);
                    va
                } else {
                    let (a, b) = (self.vector_read(va, t0), self.vector_operand(vm));
                    self.asm.vector(VPANDN, t0, a, b);
                    vn
                };
                let last = self.vector_operand(last);
                self.asm.vector(VPXOR, to, t0, last);
                self.vector_write(vd, to);
            }
            Inst::Xar { vd, vn, vm, rotate } => {
                let (a, b) = self.vector_either(vn, vm, t0);
                self.asm.vector(VPXOR, t0, a, b);
                let to = self.vector_dest(vd, t0);
                self.rotate_quads(to, t0, rotate);
                self.vector_write(vd, to);
            }
            Inst::V3Long {
                op: V3LongOp::Pmull,
                esz: Size::D,
                lanes,
                vd,
                vn,
                vm,
            } => {
                let to = self.vector_dest(vd, t0);
                let halves = if lanes == Lanes::Full { 0x11 } else { 0 };
                let (a, b) = self.vector_either(vn, vm, t0);
                self.asm.vector_imm(VPCLMULQDQ, to, a, b, halves);
                self.vector_write(vd, to);
            }
            Inst::V3Long {
                op: V3LongOp::Pmull,
                ..
            }
            | Inst::V3 { op: V3Op::Pmul, .. } => self.operate(),
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    /// `to = from ror by`. Changes the second scratch register; `from` may be the first.
    fn rotate_quads(&mut self, to: Xmm, from: Xmm, by: u8) {
        let [_, t1, _] = self.vector_scratch();
        if by == 0 {
            self.asm.vector_copy(to, from);
        } else if self.avx512() {
            self.vector_shift(RORQ, to, from, by);
        } else if by.is_multiple_of(8) {
            let bytes = shuffle(|i| i & 8 | (i + by / 8) & 7);
            let bytes = self.asm.constant(bytes);
            self.asm.vector(VPSHUFB, to, from, bytes);
        } else {
            self.vector_shift(SRLQ, t1, from, by);
            self.vector_shift(SLLQ, to, from, 64 - by);
            self.asm.vector(VPOR, to, to, t1);
        }
    }

    /// A register that instructions without EVEX can name: the value's, or `scratch`.
    fn vector_low(&mut self, from: V, scratch: Xmm) -> Xmm {
        let home = self.vector_read(from, scratch);
        if home.0 < 16 {
            return home;
        }
        self.asm.vector_copy(scratch, home);
        scratch
    }

    fn sha(&mut self, (map, opcode): Sha, to: Xmm, from: Xmm) {
        self.sha_with(map, opcode, to, from, None);
    }

    fn sha_with(&mut self, map: u8, opcode: u8, to: Xmm, from: Xmm, value: Option<u8>) {
        self.vector_halves_are_clear();
        self.asm.sha(map, opcode, to, from, value);
    }

    // ------------------------------------------------------------------ AES, and two operands

    /// The second scratch register, with the four words of this one the other way round.
    fn backwards(&mut self, from: V) -> Xmm {
        let [_, t1, _] = self.vector_scratch();
        if !self.vector_has_spread(Spread::Backwards(from)) {
            let words = self.vector_operand(from);
            self.vector1_imm(VPSHUFD, t1, words, BACKWARDS);
            self.vector_spread_is(Spread::Backwards(from));
        }
        t1
    }

    fn hash_of_two(&mut self, op: Crypto2Op, d: V, n: V) -> Done {
        use Crypto2Op::*;
        let [t0, t1, t2] = self.vector_scratch();
        let to = self.vector_dest(d, t0);
        match op {
            Aese | Aesd => return self.rounds_of_aes(&Inst::Crypto2 { op, vd: d, vn: n }),
            Aesmc => {
                // The last round of decryption undoes all but the mixing of a round of encryption.
                let from = self.vector_read(n, t0);
                let zero = self.asm.constant(0);
                self.asm.vector(VAESDECLAST, t0, from, zero);
                self.asm.vector(VAESENC, to, t0, zero);
                self.vector_write(d, to);
            }
            Aesimc => {
                let from = self.vector_low(n, t0);
                let to = if to.0 < 16 { to } else { t0 };
                self.vector1(VAESIMC, to, from);
                self.vector_write(d, to);
            }
            Sha1h if self.plan.features.has(state::Features::SHA) => {
                // x86's adds the first word, rotated, to the last of four, which here are zeros. That word is of a state which the
                // instruction before this one or behind it has the other way round too.
                let state = self.backwards(n);
                self.vector_set(t2, 0);
                self.asm.vector_copy(t0, state);
                self.sha(SHA1NEXTE, t0, t2);
                self.vector_shift(SRLDQ, to, t0, 12);
                self.vector_write_low(d, Size::S, to);
            }
            Sha1h => {
                match self.vector_operand(n) {
                    Vm::Mem(slot) => self.asm.rorx(Width::B32, RAX, slot, 2),
                    _ => {
                        let from = self.vector_read(n, t0);
                        let low = VMOVD_STORE;
                        self.asm.general_from_reg(low, Width::B32, RAX, from);
                        self.asm.rorx(Width::B32, RAX, RAX, 2);
                    }
                }
                self.asm
                    .vector_from(VMOVD, Width::B32, to, Xmm(0), Rm::Reg(RAX));
                self.vector_write_low(d, Size::S, to);
            }
            Sha1su1 if self.plan.features.has(state::Features::SHA) => {
                let (words, last) = (self.vector_operand(d), self.vector_operand(n));
                self.vector1_imm(VPSHUFD, t0, words, BACKWARDS);
                self.vector1_imm(VPSHUFD, t2, last, BACKWARDS);
                self.sha(SHA1MSG2, t0, t2);
                self.vector1_imm(VPSHUFD, to, t0, BACKWARDS);
                self.vector_write(d, to);
            }
            Sha1su1 => {
                // d ^ n >> 32, each word rotated by 1; the last word also gets the first one's result,
                // rotated by 1 more.
                let from = self.vector_read(n, t0);
                self.vector_shift(SRLDQ, t0, from, 4);
                let old = self.vector_operand(d);
                self.asm.vector(VPXOR, t0, t0, old);
                self.vector_shift(SLLDQ, t2, t0, 12);
                if self.avx512() {
                    self.vector_shift(ROLD, t0, t0, 1);
                    self.vector_shift(ROLD, t2, t2, 2);
                } else {
                    self.vector_shift(SRLD, t1, t0, 31);
                    self.asm.vector(VPADDD, t0, t0, t0);
                    self.asm.vector(VPOR, t0, t0, t1);
                    self.vector_shift(SLLD, t1, t2, 2);
                    self.vector_shift(SRLD, t2, t2, 30);
                    self.asm.vector(VPXOR, t0, t0, t1);
                }
                self.asm.vector(VPXOR, to, t0, t2);
                self.vector_write(d, to);
            }
            Sha256su0 if self.plan.features.has(state::Features::SHA) => {
                let from = self.vector_low(n, t1);
                // It works on a register, as ARM's does, but not on one of the upper 16.
                let to = self.vector_home(d).filter(|home| home.0 < 16).unwrap_or(t0);
                let old = self.vector_read(d, t0);
                self.asm.vector_copy(to, old);
                self.sha(SHA256MSG1, to, from);
                self.vector_write(d, to);
            }
            Sha512su0 if self.plan.features.has(state::Features::SHA512) => {
                let old = self.vector_read(d, t0);
                let from = self.vector_operand(n);
                self.asm.vector_imm(VINSERTI128, t0, old, from, 1);
                // Of its second source it takes only what is of no use here.
                self.vector1(VSHA512MSG1, t0, t0);
                self.vector_write(d, t0);
            }
            Sha256su0 => self.first_schedule(Size::S, d, n),
            Sha512su0 => self.first_schedule(Size::D, d, n),
            Sm4e => return Err(Uncovered),
        }
        Ok(())
    }

    /// `t1` = SHA-2's lower-case sigma of `t0`: it rotated by `a`, by `b`, and shifted by `c`.
    pub(super) fn sigma(&mut self, esz: Size, [a, b, c]: [u8; 3]) {
        let [t0, t1, t2] = self.vector_scratch();
        self.vector_shift(of(PSRL, esz), t1, t0, c);
        if self.avx512() {
            let rotate = if esz == Size::S { RORD } else { RORQ };
            self.vector_shift(rotate, t2, t0, a);
            self.vector_shift(rotate, t0, t0, b);
            return self.asm.vector_imm(VPTERNLOGQ, t1, t2, t0, XOR3);
        }
        for by in [a, b] {
            if esz == Size::D && by == 8 {
                // Whole bytes.
                let bytes = self.asm.constant(0x080f_0e0d_0c0b_0a09_0007_0605_0403_0201);
                self.asm.vector(VPSHUFB, t2, t0, bytes);
                self.asm.vector(VPXOR, t1, t1, t2);
                continue;
            }
            self.vector_shift(of(PSRL, esz), t2, t0, by);
            self.asm.vector(VPXOR, t1, t1, t2);
            self.vector_shift(of(PSLL, esz), t2, t0, esz.bits() as u8 - by);
            self.asm.vector(VPXOR, t1, t1, t2);
        }
    }

    /// SHA256SU0 or SHA512SU0.
    fn first_schedule(&mut self, esz: Size, d: V, n: V) {
        let [t0, t1, _] = self.vector_scratch();
        let (add, by) = if esz == Size::S {
            (VPADDD, [7, 18, 3])
        } else {
            (VPADDQ, [1, 8, 7])
        };
        let (high, low) = (self.vector_read(n, t0), self.vector_operand(d));
        self.asm
            .vector_imm(VPALIGNR, t0, high, low, esz.bytes() as u8);
        self.sigma(esz, by);
        let (old, to) = (self.vector_operand(d), self.vector_dest(d, t0));
        self.asm.vector(add, to, t1, old);
        self.vector_write(d, to);
    }

    /// SHA512SU1.
    fn sha512_second_schedule(&mut self, [d, n, m]: [V; 3]) {
        let [t0, t1, _] = self.vector_scratch();
        let from = self.vector_read(n, t0);
        self.asm.vector_copy(t0, from);
        self.sigma(Size::D, [19, 61, 6]);
        let words = self.vector_operand(m);
        self.asm.vector(VPADDQ, t1, t1, words);
        let (old, to) = (self.vector_operand(d), self.vector_dest(d, t0));
        self.asm.vector(VPADDQ, to, t1, old);
        self.vector_write(d, to);
    }

    // ------------------------------------------------------------------ three operands

    fn hash_of_three(&mut self, op: Crypto3Op, [d, n, m]: [V; 3]) -> Done {
        use Crypto3Op::*;
        let [t0, t1, t2] = self.vector_scratch();
        let to = self.vector_dest(d, t0);
        let sha = self.plan.features.has(state::Features::SHA);
        match op {
            Sha1su0 => {
                let (high, low) = (self.vector_read(n, t0), self.vector_operand(d));
                self.asm.vector_imm(VPALIGNR, t0, high, low, 8);
                self.asm.vector(VPXOR, t0, t0, low);
                let last = self.vector_operand(m);
                self.asm.vector(VPXOR, to, t0, last);
            }
            Rax1 => {
                if self.avx512() {
                    let from = self.vector_read(m, t0);
                    self.vector_shift(ROLQ, t0, from, 1);
                } else {
                    let from = self.vector_read(m, t0);
                    self.vector_shift(SRLQ, t1, from, 63);
                    self.asm.vector(VPADDQ, t0, from, from);
                    self.asm.vector(VPOR, t0, t0, t1);
                }
                let last = self.vector_operand(n);
                self.asm.vector(VPXOR, to, t0, last);
            }
            Sha1c | Sha1p | Sha1m if sha => {
                let (function, key) = match op {
                    Sha1c => (0, 0x5a82_7999),
                    Sha1p => (1, 0x6ed9_eba1),
                    _ => (2, 0x8f1b_bcdc),
                };
                // x86 has the words the other way round, adds the constant itself, and takes E with the
                // first word.
                let words = self.vector_operand(m);
                self.vector1_imm(VPSHUFD, t0, words, BACKWARDS);
                let key = self.asm.constant(splat(Size::S, key));
                self.asm.vector(VPSUBD, t0, t0, key);
                let e = self.vector_read(n, t2);
                self.vector_shift(SLLDQ, t2, e, 12);
                self.asm.vector(VPADDD, t0, t0, t2);
                let state = self.backwards(d);
                let (map, opcode) = SHA1RNDS4;
                self.sha_with(map, opcode, state, t0, Some(function));
                let to = self.vector_dest(d, t0);
                self.vector1_imm(VPSHUFD, to, state, BACKWARDS);
                self.vector_write(d, to);
                // The next four rounds begin with it, and need not wait for it to be turned round twice.
                self.vector_spread_is(Spread::Backwards(d));
                return Ok(());
            }
            Sha256h | Sha256h2 if sha => {
                let (abcd, efgh) = if op == Sha256h { (d, n) } else { (n, d) };
                let both = if op == Sha256h {
                    self.other_half([d, n, m])
                } else {
                    None
                };
                self.four_rounds(abcd, efgh, m);
                // Of the new ABEF and CDGH, the first shuffle takes abcd, the second efgh.
                let back = if op == Sha256h { FIRST } else { SECOND };
                self.asm.vector_imm(VSHUFPS, to, t1, t2, back);
                self.vector_write(d, to);
                if let Some(between) = both {
                    let to = self.vector_dest(n, t0);
                    self.asm.vector_imm(VSHUFPS, to, t1, t2, SECOND);
                    self.vector_write(n, to);
                    self.vector_rounds_are([d, n]);
                    if let Some((op, registers)) = between {
                        return self.hash_of_three(op, registers);
                    }
                }
                return Ok(());
            }
            Sha256su1 => {
                // Of the scratch registers only the first: the others have the state of the rounds.
                let (high, low) = (self.vector_read(m, t0), self.vector_operand(n));
                self.asm.vector_imm(VPALIGNR, t0, high, low, 4);
                let old = self.vector_operand(d);
                self.asm.vector(VPADDD, t0, t0, old);
                if sha {
                    let last = self.vector_low(m, t1);
                    self.sha(SHA256MSG2, t0, last);
                    self.vector_write(d, t0);
                } else {
                    self.schedule_words(d, m);
                }
                return Ok(());
            }
            Sha512su1 if self.plan.features.has(state::Features::SHA512) => {
                let (old, words) = self.vector_either(d, m, t0);
                self.asm.vector(VPADDQ, t0, old, words);
                let from = self.vector_read(n, t1);
                self.asm.vector_imm(VINSERTI128, t1, from, from, 1);
                self.vector1(VSHA512MSG2, t0, t1);
                self.vector_write(d, t0);
                return Ok(());
            }
            Sha512su1 => {
                self.sha512_second_schedule([d, n, m]);
                return Ok(());
            }
            Sha512h if let Some(pair) = self.both_halves([d, n, m]) => {
                if self.plan.features.has(state::Features::SHA512) {
                    self.sha512_pair_at_once(&pair);
                } else {
                    self.sha512_pair(&pair);
                }
                for inst in pair.others.iter().flatten() {
                    match *inst {
                        // Without what x86 has for them: it needs upper halves of `ymm`, and registers have changed by now (rule 2 of
                        // docs/interfaces/rules.md, section 9).
                        Inst::Crypto2 { vd, vn, .. } => self.first_schedule(Size::D, vd, vn),
                        Inst::Crypto3 { vd, vn, vm, .. } => {
                            self.sha512_second_schedule([vd, vn, vm]);
                        }
                        _ => self.vector_lanes(inst)?,
                    }
                }
                return Ok(());
            }
            Sha512h | Sha512h2 if self.plan.features.has(state::Features::SHA512) => {
                self.sha512_at_once(op == Sha512h, [d, n, m]);
                return Ok(());
            }
            Sha512h | Sha512h2 => {
                match self.vector_home(m).filter(|_| self.avx512()) {
                    Some(state) if op == Sha512h => self.sha512_e(d, n, state),
                    Some(state) => self.sha512_a(d, n, state),
                    None => self.sha512(op == Sha512h, [d, n, m]),
                }
                return Ok(());
            }
            Sha256h | Sha256h2 => {
                let first = op == Sha256h;
                self.displace(&self.rounds_in());
                let both = if first {
                    self.other_half([d, n, m])
                } else {
                    None
                };
                let state = if first { [d, n] } else { [n, d] };
                let new = self.four_rounds_in_general(state, m);
                let (abcd, efgh) = new.split_at(4);
                self.vector_from_words(d, if first { abcd } else { efgh });
                if both.is_some() {
                    self.vector_from_words(n, efgh);
                }
                self.put_back();
                if let Some(Some((op, registers))) = both {
                    return self.hash_of_three(op, registers);
                }
                return Ok(());
            }
            Sha1c | Sha1p | Sha1m => {
                self.displace(&self.rounds_in()[..5]);
                let state = self.four_sha1_rounds(op, [d, n, m]);
                self.vector_from_words(d, &state);
                self.put_back();
                return Ok(());
            }
            Sm3partw1 | Sm3partw2 | Sm4ekey => return Err(Uncovered),
        }
        self.vector_write(d, to);
        Ok(())
    }

    /// SHA256H of these is about to be emitted. If SHA256H2 for the same rounds follows, both become one
    /// here, as x86's instructions give both halves of the state; and what may stand between them, to be
    /// emitted behind them.
    fn other_half(&mut self, [d, n, m]: [V; 3]) -> Option<Option<(Crypto3Op, [V; 3])>> {
        // SHA256H2 wants what `d` was. Code that uses both has a copy of that.
        let is_it = |emitter: &Self, inst: &Inst| {
            matches!(*inst, Inst::Crypto3 { op: Crypto3Op::Sha256h2, vd, vn, vm }
                if vd == n && vm == m && vn != d && emitter.vector_are_same(vn, d))
        };
        if d == n || d == m || n == m {
            return None;
        }
        let next = self.next()?;
        if is_it(self, &next) {
            self.fuse();
            return Some(None);
        }
        let Inst::Crypto3 { op, vd, vn, vm } = next else {
            return None;
        };
        let (last, _) = self.ahead(1)?;
        let Inst::Crypto3 { vn: old, .. } = last else {
            return None;
        };
        let apart = [vd, vn, vm].iter().all(|v| ![d, n].contains(v)) && ![m, old].contains(&vd);
        if op != Crypto3Op::Sha256su1 || !apart || !is_it(self, &last) {
            return None;
        }
        self.fuse();
        self.fuse();
        Some(Some((op, [vd, vn, vm])))
    }

    /// Four rounds of SHA-256 by the CPU's instructions. The new state is in the second scratch register,
    /// ABEF, and in the third, CDGH. The old one is taken from there too if the rounds before left it: it
    /// has gone to its registers as well, so whatever comes in between finds the ARM state exact.
    fn four_rounds(&mut self, abcd: V, efgh: V, words: V) {
        let [t0, t1, t2] = self.vector_scratch();
        if !self.vector_has_rounds([abcd, efgh]) {
            let (low, high) = (self.vector_read(efgh, t1), self.vector_operand(abcd));
            self.asm.vector_imm(VSHUFPS, t2, low, high, FIRST);
            self.asm.vector_imm(VSHUFPS, t1, low, high, SECOND);
        }
        let words = self.vector_operand(words);
        self.vector1(VMOVDQA, t0, words);
        self.sha(SHA256RNDS2, t2, t1);
        self.vector1_imm(VPSHUFD, t0, t0, 0b1110);
        self.sha(SHA256RNDS2, t1, t2);
    }

    /// Where the words of a register can be read from: its place in the vCPU, or the scratch words with this number.
    fn vector_words(&mut self, from: V, waiting: u8) -> impl Fn(usize) -> Mem + use<> {
        let at = match self.vector_operand(from) {
            Vm::Mem(slot) => slot,
            _ => {
                let [t0, ..] = self.vector_scratch();
                let home = self.vector_read(from, t0);
                self.asm.vector_store_all(Self::waiting(waiting), home);
                Self::waiting(waiting)
            }
        };
        move |n| above(at, 4 * n as i32)
    }

    /// The register = these four words, whose registers change. Not by way of memory: a load of 16 bytes would wait until the stores
    /// of their parts are done.
    fn vector_from_words(&mut self, to: V, words: &[Gpr]) {
        let [t0, t1, _] = self.vector_scratch();
        for (half, pair) in [t0, t1].into_iter().zip(words.chunks(2)) {
            self.asm.shift(Width::B64, Shift::Shl, pair[1], 32);
            self.asm.alu(Width::B64, Alu::Or, pair[1], pair[0]);
            let from = Rm::Reg(pair[1]);
            self.asm.vector_from(VMOVD, Width::B64, half, Xmm(0), from);
        }
        let home = self.vector_dest(to, t0);
        self.asm.vector(VPUNPCKLQDQ, home, t0, t1);
        self.vector_write(to, home);
    }

    /// `to += from ror a ^ from ror b ^ from ror c`.
    fn add_sigma(&mut self, width: Width, to: Gpr, from: Gpr, by: [u8; 3]) {
        self.asm.rorx(width, RAX, from, by[0]);
        for by in [by[1], by[2]] {
            self.asm.rorx(width, RCX, from, by);
            self.asm.alu(width, Alu::Xor, RAX, RCX);
        }
        self.asm.alu(width, Alu::Add, to, RAX);
    }

    /// `to += if ? then : other`, bit by bit.
    fn add_chosen(&mut self, width: Width, to: Gpr, [if_, then, other]: [Gpr; 3]) {
        // No bit is in both parts.
        self.asm.andn(width, RAX, if_, other);
        self.asm.mov(width, RCX, if_);
        self.asm.alu(width, Alu::And, RCX, then);
        for part in [RAX, RCX] {
            self.asm.alu(width, Alu::Add, to, part);
        }
    }

    /// A round of SHA-2, of SHA-256 in 32 bits and of SHA-512 in 64, with `word`, which has its constant, and the state from A to H
    /// in `state`, for the next round too. `differ` has where B and C differ, and then where the new ones do.
    pub(super) fn round_of_sha2(
        &mut self,
        width: Width,
        state: &mut [Gpr; 8],
        differ: &mut [Gpr; 2],
        word: Mem,
    ) {
        let (big, small) = match width {
            Width::B64 => ([28, 34, 39], [14, 18, 41]),
            _ => ([2, 13, 22], [6, 11, 25]),
        };
        let [a, b, _, d, e, f, g, h] = *state;
        self.asm.alu(width, Alu::Add, h, word);
        // The sigma of E takes the longest, and the next round waits for this sum: so it comes last.
        self.add_chosen(width, h, [e, f, g]);
        self.add_sigma(width, h, e, small);
        self.asm.alu(width, Alu::Add, d, h);
        self.add_sigma(width, h, a, big);
        // What most of A, B and C have is B, but where A and B differ and B and C do as well. One round's A and B are the next one's
        // B and C.
        let [before, now] = *differ;
        self.asm.mov(width, now, a);
        self.asm.alu(width, Alu::Xor, now, b);
        self.asm.alu(width, Alu::And, before, now);
        self.asm.alu(width, Alu::Xor, before, b);
        self.asm.alu(width, Alu::Add, h, before);
        *differ = [now, before];
        state.rotate_right(1);
    }

    fn rounds_in(&self) -> [Gpr; 9] {
        if self.plan.wide {
            WIDE_ROUNDS_IN
        } else {
            ROUNDS_IN
        }
    }

    /// Four rounds of SHA-256 in [`ROUNDS_IN`], and the new state there: from A to H.
    fn four_rounds_in_general(&mut self, [abcd, efgh]: [V; 2], words: V) -> [Gpr; 8] {
        let [state @ .., last] = self.rounds_in();
        let mut state: [Gpr; 8] = state;
        let halves = [self.vector_words(abcd, 1), self.vector_words(efgh, 2)];
        let words = self.vector_words(words, 0);
        for (n, &register) in state.iter().enumerate() {
            self.asm.mov(Width::B32, register, halves[n / 4](n % 4));
        }
        let mut differ = [last, RDX];
        self.asm.mov(Width::B32, last, state[1]);
        self.asm.alu(Width::B32, Alu::Xor, last, state[2]);
        for round in 0..4 {
            self.round_of_sha2(Width::B32, &mut state, &mut differ, words(round));
        }
        state
    }

    /// Four rounds of SHA-1 by the function of this instruction in [`ROUNDS_IN`], and the new A to D there.
    fn four_sha1_rounds(&mut self, op: Crypto3Op, [abcd, e, words]: [V; 3]) -> [Gpr; 4] {
        let [a, b, c, d, last, ..] = self.rounds_in();
        let mut state = [a, b, c, d, last];
        let (old, first) = (self.vector_words(abcd, 1), self.vector_words(e, 2));
        let words = self.vector_words(words, 0);
        for (n, register) in [a, b, c, d].into_iter().enumerate() {
            self.asm.mov(Width::B32, register, old(n));
        }
        self.asm.mov(Width::B32, last, first(0));
        for round in 0..4 {
            let [a, b, c, d, e] = state;
            self.asm.alu(Width::B32, Alu::Add, e, words(round));
            self.asm.rorx(Width::B32, RAX, a, 27);
            self.asm.alu(Width::B32, Alu::Add, e, RAX);
            if op == Crypto3Op::Sha1c {
                self.add_chosen(Width::B32, e, [b, c, d]);
            } else {
                self.asm.mov(Width::B32, RAX, b);
                self.asm.alu(Width::B32, Alu::Xor, RAX, c);
                if op == Crypto3Op::Sha1m {
                    // Most have what B and C both have, or D where they differ.
                    self.asm.mov(Width::B32, RCX, b);
                    self.asm.alu(Width::B32, Alu::And, RCX, c);
                    self.asm.alu(Width::B32, Alu::Add, e, RCX);
                    self.asm.alu(Width::B32, Alu::And, RAX, d);
                } else {
                    self.asm.alu(Width::B32, Alu::Xor, RAX, d);
                }
                self.asm.alu(Width::B32, Alu::Add, e, RAX);
            }
            self.asm.rorx(Width::B32, b, b, 2);
            state.rotate_right(1);
        }
        let [a, b, c, d, _] = state;
        [a, b, c, d]
    }

    /// `to` = the lower half of `a` and the upper half of `b`. The blend, which more parts of a CPU can do, has no form for registers 16 to 31.
    fn halves(&mut self, to: Xmm, a: Xmm, b: impl Into<Vm>) {
        let b = b.into();
        let is_high = matches!(b, Vm::Reg(b) if b.0 >= 16);
        let (op, which) = if to.0 | a.0 < 16 && !is_high {
            (VPBLENDD, 0b1100)
        } else {
            (VSHUFPD, 0b10)
        };
        self.asm.vector_imm(op, to, a, b, which);
    }

    /// The same by x86's instruction for two rounds, which does what both of ARM's do together. Each gives it
    /// its own half of the state and zeros for the other, and takes away what these add.
    fn sha512_at_once(&mut self, first: bool, [d, n, m]: [V; 3]) {
        let [t0, t1, t2] = self.vector_scratch();
        let swapped = 0b01_00_11_10;
        let (x, y) = (self.vector_operand(n), self.vector_operand(m));
        let words = self.vector_operand(d);
        // Both rounds' words; CDGH, then ABEF, with the later letter lower.
        self.vector1_imm(VPSHUFD, t0, words, swapped);
        if first {
            // A, B and C are 0, so that the new A is what is added to the old D. H is 0, and G is off its
            // word, as it is H in the second round.
            let x = self.vector_read(n, t1);
            self.vector_set(t2, 0);
            self.halves(t2, t2, x);
            self.asm.vector(VPSUBQ, t0, t0, t2);
            self.vector1(VMOVQ, t1, y);
            self.asm.vector_imm(VINSERTI128, t2, t2, t1, 1);
            let x = self.vector_read(n, t1);
            self.halves(t1, x, y);
        } else {
            // E to H are 0, and D takes the first word away, so that the new E is 0 too.
            self.vector_set(t2, 0);
            self.asm.vector(VPSUBQ, t2, t2, t0);
            self.asm.vector(VPUNPCKLQDQ, t2, t2, x);
            self.vector1_imm(VPSHUFD, t1, y, swapped);
            for half in [t1, t2] {
                self.asm.vector_imm(VPERM2I128, half, half, half, 0x08);
            }
        }
        self.asm.vector(VSHA512RNDS2, t2, t1, t0);
        self.asm.vector_into(VEXTRACTI128, t1, t2, Some(1));
        let to = self.vector_dest(d, t0);
        if first {
            // The new E and B.
            self.asm.vector_imm(VPALIGNR, to, t1, t2, 8);
        } else {
            self.vector1_imm(VPSHUFD, to, t1, swapped);
        }
        self.vector_write(d, to);
    }

    /// The same for both of ARM's instructions, whose state is all that x86's wants. `d` has G with the word of the second round, where
    /// x86 adds it as that round's H. No other register changes before the last use of an upper half of `ymm`: a step after an
    /// interrupt would lose that (rule 2 of docs/interfaces/rules.md, section 9).
    fn sha512_pair_at_once(&mut self, pair: &Pair) {
        let [t0, t1, t2] = self.vector_scratch();
        let ([d, n, m, ..], (to, more)) = (pair.from, pair.sum);
        let [words, fg, de, c, ab] = pair.from.map(|v| self.vector_operand(v));
        self.vector_set(t2, 0);
        self.halves(t2, t2, fg);
        let old = self.vector_read(m, t1);
        self.asm.vector(VPUNPCKLQDQ, t1, old, c);
        self.asm.vector_imm(VINSERTI128, t2, t2, t1, 1);
        let old = self.vector_read(n, t1);
        self.halves(t1, old, de);
        self.vector1_imm(VPSHUFD, t0, ab, SWAPPED);
        self.asm.vector_imm(VINSERTI128, t1, t1, t0, 1);
        self.vector1_imm(VPSHUFD, t0, words, SWAPPED);
        self.asm.vector(VPSUBQ, t0, t0, t2);
        self.asm.vector(VSHA512RNDS2, t2, t1, t0);
        self.asm.vector_into(VEXTRACTI128, t1, t2, Some(1));
        // The new E and F without the old C and D are what SHA512H gives.
        let old = self.vector_read(m, t0);
        self.asm.vector(VPUNPCKLQDQ, t0, old, c);
        self.asm.vector(VPSUBQ, t0, t2, t0);
        let out = self.vector_dest(d, t1);
        self.vector1_imm(VPSHUFD, out, t1, SWAPPED);
        self.vector_write(d, out);
        let out = self.vector_dest(to, t0);
        self.vector1_imm(VPSHUFD, out, t0, SWAPPED);
        if let Some(more) = more {
            let more = self.vector_operand(more);
            self.asm.vector(VPADDQ, out, out, more);
        }
        self.vector_write(to, out);
    }

    /// SHA512H of these is about to be emitted. If SHA512H2 for the same rounds follows, and the sum that this one leaves in `d` goes
    /// elsewhere before that, all of it is one here.
    fn both_halves(&mut self, [d, n, m]: [V; 3]) -> Option<Pair> {
        /// What code has between the two at most: the words of later rounds, and that sum.
        const BETWEEN: u8 = 4;
        if self.avx512() {
            return None;
        }
        let (mut others, mut sum) = ([None; BETWEEN as usize], None);
        for at in 0..=BETWEEN {
            let (inst, _) = self.ahead(at)?;
            let (writes, reads) = match inst {
                Inst::Crypto3 {
                    op: Crypto3Op::Sha512h2,
                    vd,
                    vn,
                    vm,
                } if vd == d => {
                    let (to, more) = sum?;
                    // The others come behind both.
                    let stays = |v: V| {
                        !others
                            .iter()
                            .flatten()
                            .any(|inst| touched(inst)[0] == Some(v))
                    };
                    let touches_sum = others
                        .iter()
                        .flatten()
                        .any(|inst| touched(inst).contains(&Some(to)));
                    let is_apart =
                        !touches_sum && ![d, n, vn, vm].contains(&to) && ![vn, vm].contains(&d);
                    let mut used = [vn, vm].into_iter().chain(more);
                    if !is_apart || !used.all(stays) {
                        return None;
                    }
                    let from = [d, n, m, vn, vm];
                    let named = |v: V| from.contains(&v) || v == to || more == Some(v);
                    let others_homes = (0..32).map(V).filter(|&v| !named(v));
                    let mut homes = others_homes.filter_map(|v| self.vector_home(v));
                    let borrowed = [homes.next()?, homes.next()?];
                    (0..=at).for_each(|_| self.fuse());
                    return Some(Pair {
                        from,
                        sum: (to, more),
                        others,
                        borrowed,
                    });
                }
                Inst::V3 {
                    op: V3Op::Orr,
                    lanes: Lanes::Full,
                    vd,
                    vn,
                    vm,
                    ..
                } if vn == d && vm == d && sum.is_none() => {
                    sum = Some((vd, None));
                    continue;
                }
                Inst::V3 {
                    op: V3Op::Add,
                    esz: Size::D,
                    lanes: Lanes::Full,
                    vd,
                    vn,
                    vm,
                } if (vn == d) != (vm == d) && sum.is_none() => {
                    let more = if vn == d { vm } else { vn };
                    if more == vd {
                        return None;
                    }
                    sum = Some((vd, Some(more)));
                    continue;
                }
                Inst::Crypto2 {
                    op: Crypto2Op::Sha512su0,
                    vd,
                    vn,
                } => (vd, [vn, vn]),
                Inst::Crypto3 {
                    op: Crypto3Op::Sha512su1,
                    vd,
                    vn,
                    vm,
                }
                | Inst::VExt {
                    q: true,
                    vd,
                    vn,
                    vm,
                    ..
                } => (vd, [vn, vm]),
                _ => return None,
            };
            let touches = |v: V| writes == v || reads.contains(&v);
            if touches(d) {
                return None;
            }
            *others.get_mut(usize::from(at))? = Some(inst);
        }
        None
    }

    /// Two rounds of SHA-512, all of them: A and E go through them side by side, as the lower and the upper half of a register. Two
    /// more registers of the host than an instruction has for itself hold what would wait in memory otherwise.
    ///
    /// On a 13th-generation Core that takes 30 cycles, and 37 one after the other. With AVX-512 it is the other way round: 24 cycles
    /// on a Zen 4, and 22 one after the other.
    fn sha512_pair(&mut self, pair: &Pair) {
        let [x, sum, t] = self.vector_scratch();
        let ([d, .., a], (to, more), [u, y]) = (pair.from, pair.sum, pair.borrowed);
        self.asm.vector_store_all(Self::waiting(0), u);
        self.asm.vector_store_all(Self::waiting(1), y);
        let [words, fg, de, c, ab] = pair.from.map(|v| self.vector_operand(v));

        let old = self.vector_read(a, x);
        self.asm.vector_imm(VPBLENDD, x, old, de, 0b1100);
        self.both_sigmas(sum, x, [t, x]);
        self.vector1_imm(VPSHUFD, u, fg, TWICE_LOWER);
        self.asm.vector_store_all(Self::waiting(2), u);
        for (op, by) in [(VPXOR, fg), (VPAND, de), (VPXOR, fg), (VPADDQ, words)] {
            self.asm.vector(op, u, u, by);
        }
        // Most of A, B and C: A, changed where both others differ from it.
        self.vector1_imm(VPSHUFD, y, ab, SWAPPED);
        self.asm.vector(VPXOR, y, y, ab);
        self.asm.vector_store_all(Self::waiting(3), y);
        let old = self.vector_read(a, t);
        self.asm.vector(VPXOR, t, old, c);
        self.asm.vector(VPAND, y, y, t);
        self.asm.vector(VPXOR, y, y, ab);
        self.asm.vector_imm(VPBLENDD, u, y, u, 0b1100);
        self.asm.vector(VPADDQ, sum, sum, u);
        // What the round adds to D stays in the upper half of `y`.
        self.asm.vector(VPUNPCKHQDQ, y, sum, sum);
        self.vector1_imm(VPSHUFD, t, de, SWAPPED);
        self.asm.vector_imm(VPBLENDD, t, sum, t, 0b1100);
        self.asm.vector(VPADDQ, x, t, y);

        self.both_sigmas(sum, x, [t, u]);
        self.asm.vector_load_all(t, Self::waiting(2));
        self.asm.vector(VPXOR, u, t, de);
        self.asm.vector(VPAND, u, u, x);
        self.asm.vector(VPXOR, u, u, t);
        self.vector1_imm(VPSHUFD, t, words, SWAPPED);
        self.asm.vector(VPADDQ, u, u, t);
        self.asm.vector(VPUNPCKHQDQ, y, u, y);
        self.asm.vector(VPXOR, u, x, ab);
        self.asm.vector(VPAND, u, u, Self::waiting(3));
        self.asm.vector(VPXOR, u, u, ab);
        self.asm.vector(VPUNPCKLQDQ, u, u, y);
        self.asm.vector(VPADDQ, sum, sum, u);
        self.asm.vector(VPUNPCKHQDQ, y, sum, y);
        self.asm.vector(VPADDQ, sum, sum, y);

        let out = self.vector_dest(d, sum);
        self.asm.vector(VPUNPCKLQDQ, out, sum, x);
        self.vector_write(d, out);
        if let Some(more) = more {
            let (more, out) = (self.vector_operand(more), self.vector_dest(to, y));
            self.asm.vector(VPADDQ, out, y, more);
            self.vector_write(to, out);
        } else {
            self.vector_write(to, y);
        }
        self.asm.vector_load_all(u, Self::waiting(0));
        self.asm.vector_load_all(y, Self::waiting(1));
    }

    /// `to` = SHA-512's sums of three rotations: that for A of the lower half of `from`, that for E of the upper one. The last of
    /// `free` may be `from`.
    ///
    /// A product without carries is the number shifted left by each of the other's bits, with exclusive or: so its two halves
    /// together, with exclusive or again, are the number rotated by each. Shifts would take 11 instructions, this takes 5.
    fn both_sigmas(&mut self, to: Xmm, from: Xmm, free: [Xmm; 2]) {
        let bits = |turns: [u32; 3]| turns.iter().fold(0, |all, by| all | 1u128 << (64 - by));
        let turns = bits([14, 18, 41]) << 64 | bits([28, 34, 39]);
        let turns = self.asm.constant(turns);
        let [of_e, crossed] = free;
        self.asm.vector_imm(VPCLMULQDQ, to, from, turns, 0x00);
        self.asm.vector_imm(VPCLMULQDQ, of_e, from, turns, 0x11);
        self.asm.vector_imm(VPALIGNR, crossed, of_e, to, 8);
        self.asm.vector_imm(VPBLENDD, to, to, of_e, 0b1100);
        self.asm.vector(VPXOR, to, to, crossed);
    }

    /// SHA512H with AVX-512: two rounds in the upper halves, with nothing in memory. `state` has D and E, the latter above it, and
    /// `n` F and G. What waits for the round before is `state` alone: 10 instructions, one after the other.
    fn sha512_e(&mut self, d: V, n: V, state: Xmm) {
        let [t0, t1, t2] = self.vector_scratch();
        let (words, others) = (self.vector_operand(d), self.vector_operand(n));
        for (to, by) in [(t1, 14), (t2, 18), (t0, 41)] {
            self.vector_shift(RORQ, to, state, by);
        }
        self.asm.vector_imm(VPTERNLOGQ, t1, t2, t0, XOR3);
        self.vector1_imm(VPSHUFD, t2, others, TWICE_LOWER);
        self.asm.vector_imm(VPTERNLOGQ, t2, state, others, CHOOSE);
        self.asm.vector(VPADDQ, t1, t1, t2);
        self.vector1_imm(VPSHUFD, t0, state, SWAPPED);
        self.asm.vector(VPADDQ, t0, t0, words);
        // The new E. The sum without its word stays below it, as the words are added to both halves in the end.
        self.asm.vector(VPADDQ, t0, t0, t1);
        self.asm.vector(VPUNPCKHQDQ, t1, t1, t0);
        self.sigma_of_top(t2, t0, t1, [4, 27, 14]);
        self.vector1_imm(VPSHUFD, t0, others, TWICE_LOWER);
        self.asm.vector_imm(VPTERNLOGQ, t0, t1, state, CHOOSE_FIRST);
        self.asm.vector(VPADDQ, t2, t2, t0);
        self.asm.vector_imm(VPALIGNR, t2, t1, t2, 8);
        let to = self.vector_dest(d, t0);
        self.asm.vector(VPADDQ, to, t2, words);
        self.vector_write(d, to);
    }

    /// SHA512H2 with AVX-512: two rounds in the lower halves. `state` has A and B, the latter above it, and `n` C.
    fn sha512_a(&mut self, d: V, n: V, state: Xmm) {
        let [t0, t1, t2] = self.vector_scratch();
        let (words, others) = (self.vector_operand(d), self.vector_operand(n));
        for (to, by) in [(t1, 28), (t2, 34), (t0, 39)] {
            self.vector_shift(RORQ, to, state, by);
        }
        self.asm.vector_imm(VPTERNLOGQ, t1, t2, t0, XOR3);
        self.vector1_imm(VPSHUFD, t2, state, SWAPPED);
        self.asm.vector_imm(VPTERNLOGQ, t2, state, others, MOST);
        self.asm.vector(VPADDQ, t1, t1, t2);
        self.vector1_imm(VPSHUFD, t0, words, SWAPPED);
        self.asm.vector(VPADDQ, t1, t1, t0);
        // The new A, twice.
        self.asm.vector(VPUNPCKLQDQ, t0, t1, t1);
        self.sigma_of_top(t2, t1, t0, [6, 11, 28]);
        self.vector1_imm(VPSHUFD, t1, state, SWAPPED);
        self.asm.vector_imm(VPTERNLOGQ, t1, state, t0, MOST);
        self.asm.vector(VPADDQ, t2, t2, t1);
        self.asm.vector(VPADDQ, t2, t2, words);
        let to = self.vector_dest(d, t0);
        self.asm.vector(VPUNPCKLQDQ, to, t2, t0);
        self.vector_write(d, to);
    }

    /// `to` = `from`, it rotated by the first of these and by the second, with exclusive or, and all rotated by the third: with one
    /// register less than three rotations take. `from` is of no use afterwards, and `copy` is the same in the half that counts.
    fn sigma_of_top(&mut self, to: Xmm, from: Xmm, copy: Xmm, [first, second, all]: [u8; 3]) {
        self.vector_shift(RORQ, to, from, first);
        self.vector_shift(RORQ, from, from, second);
        self.asm.vector_imm(VPTERNLOGQ, to, from, copy, XOR3);
        self.vector_shift(RORQ, to, to, all);
    }

    /// SHA512H (`first`) or SHA512H2: two rounds, of which the second starts with what the first gives.
    /// That is the upper half of the result, and the second gives the lower one.
    ///
    /// Only the lower half of a register counts here until the last step. What a round is about, E or A, is
    /// in the first scratch register, and then its sum.
    fn sha512(&mut self, first: bool, [d, n, m]: [V; 3]) {
        let [t0, t1, t2] = self.vector_scratch();
        let waiting = Self::waiting(0);
        let [old, x, y] = [d, n, m].map(|v| self.vector_operand(v));
        let turns = if first { [14, 18, 41] } else { [28, 34, 39] };
        if first {
            self.upper_quad(t0, m);
            self.large_sigma(turns);
            self.choose_quads(n, x, false);
        } else {
            let from = self.vector_read(m, t0);
            self.asm.vector_copy(t0, from);
            self.large_sigma(turns);
            self.majority_of_quads(x, m);
        }
        self.upper_quad(t2, d);
        self.asm.vector(VPADDQ, t0, t0, t2);
        self.asm.vector(VPADDQ, t0, t0, t1);
        self.asm.vector_store(VMOVQ_STORE, waiting, t0);
        if first {
            self.asm.vector(VPADDQ, t0, t0, y);
            self.large_sigma(turns);
            self.choose_quads(m, x, true);
        } else {
            self.large_sigma(turns);
            self.majority_of_quads(y, m);
        }
        self.asm.vector(VPADDQ, t0, t0, old);
        self.asm.vector(VPADDQ, t0, t0, t1);
        let to = self.vector_dest(d, t0);
        self.asm.vector(VMOVHPS, to, t0, waiting);
        self.vector_write(d, to);
    }

    /// The lower half of `to` = the upper half of a register.
    fn upper_quad(&mut self, to: Xmm, from: V) {
        match self.vector_part(from, 8) {
            Some(slot) => self.vector1(VMOVQ, to, slot),
            None => {
                let from = self.vector_read(from, to);
                self.vector_shift(SRLDQ, to, from, 8);
            }
        }
    }

    /// `t1` = `t0` rotated by each of these, with exclusive or. It leaves `t0` as it is.
    fn large_sigma(&mut self, turns: [u8; 3]) {
        let [t0, t1, t2] = self.vector_scratch();
        for (n, by) in turns.into_iter().enumerate() {
            let to = if n == 0 { t1 } else { t2 };
            if self.avx512() {
                self.vector_shift(RORQ, to, t0, by);
            } else {
                self.vector_shift(SRLQ, to, t0, by);
                if n != 0 {
                    self.asm.vector(VPXOR, t1, t1, t2);
                }
                self.vector_shift(SLLQ, t2, t0, 64 - by);
            }
            if n != 0 || !self.avx512() {
                self.asm.vector(VPXOR, t1, t1, t2);
            }
        }
    }

    /// `t0` = where a bit of it is set, that of the upper half of `upper` or of `lower`, and else the other
    /// one's.
    fn choose_quads(&mut self, upper: V, lower: Vm, upper_where_set: bool) {
        let [t0, _, t2] = self.vector_scratch();
        self.upper_quad(t2, upper);
        if self.avx512() {
            let table = if upper_where_set {
                0b1100_1010
            } else {
                0b1010_1100
            };
            return self.asm.vector_imm(VPTERNLOGQ, t0, t2, lower, table);
        }
        // The one for clear bits, changed where they differ and the bit is set.
        self.asm.vector(VPXOR, t2, t2, lower);
        self.asm.vector(VPAND, t2, t2, t0);
        if upper_where_set {
            self.asm.vector(VPXOR, t0, t2, lower);
        } else {
            self.upper_quad(t0, upper);
            self.asm.vector(VPXOR, t0, t0, t2);
        }
    }

    /// `t0` = the bits that most of these have: it, `other`, and the upper half of `m`. It or `other` is the
    /// lower half of `m`.
    fn majority_of_quads(&mut self, other: Vm, m: V) {
        let [t0, _, t2] = self.vector_scratch();
        self.upper_quad(t2, m);
        if self.avx512() {
            return self.asm.vector_imm(VPTERNLOGQ, t0, t2, other, 0b1110_1000);
        }
        // That lower half, changed where both others differ from it.
        let lower = self.vector_operand(m);
        self.asm.vector(VPXOR, t0, t0, other);
        self.asm.vector(VPXOR, t2, t2, lower);
        self.asm.vector(VPAND, t0, t0, t2);
        self.asm.vector(VPXOR, t0, t0, lower);
    }

    /// The end of SHA256SU1 without x86's instruction: `d` = t0 and the sigma of two words of `m` and
    /// then of the two that this gives.
    fn schedule_words(&mut self, d: V, m: V) {
        let [t0, t1, _] = self.vector_scratch();
        let waiting = Self::waiting(0);
        self.asm.vector_store_all(waiting, t0);
        let last = self.vector_operand(m);
        self.vector1_imm(VPSHUFD, t0, last, 0b11_11_10_10);
        self.sigma_of_even_words();
        self.vector1_imm(VPSHUFD, t0, t1, 0b11_10_10_00);
        self.vector1(VMOVQ, t0, t0);
        self.asm.vector(VPADDD, t0, t0, waiting);
        self.asm.vector_store_all(waiting, t0);
        self.vector1_imm(VPSHUFD, t0, t0, 0b01_01_00_00);
        self.sigma_of_even_words();
        self.vector1_imm(VPSHUFD, t0, t1, 0b10_00_00_00);
        self.vector_shift(SRLDQ, t0, t0, 8);
        self.vector_shift(SLLDQ, t0, t0, 8);
        let to = self.vector_dest(d, t0);
        self.asm.vector(VPADDD, to, t0, waiting);
        self.vector_write(d, to);
    }

    /// `t1` = SHA-256's second lower-case sigma of the even words of `t0`, each of which has a copy above
    /// it: so a shift of 64 bits rotates.
    fn sigma_of_even_words(&mut self) {
        let [t0, t1, t2] = self.vector_scratch();
        self.vector_shift(SRLD, t1, t0, 10);
        for by in [17, 19] {
            self.vector_shift(SRLQ, t2, t0, by);
            self.asm.vector(VPXOR, t1, t1, t2);
        }
    }
}
