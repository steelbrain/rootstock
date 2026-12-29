//! Moves between lanes, between vector and general registers, and constants: everything that computes
//! nothing.

use a64::{Inst, Lanes, Reg, Size, V, V2Op, V3Op, VImmOp};

use crate::asm::{Off, RAX, Vm, Width, Xmm};
use crate::emit::{Done, Emitter, Uncovered};
use crate::vop::*;

use super::{
    PBROADCAST, PSLL, PSRL, PUNPCKH, PUNPCKL, SRLDQ, ZERO, covered, of, ones, shuffle, splat, wider,
};

/// The general registers' width for an element.
fn width(esz: Size) -> Width {
    match esz {
        Size::B => Width::B8,
        Size::H => Width::B16,
        Size::S => Width::B32,
        Size::D | Size::Q => Width::B64,
    }
}

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn vector_lanes(&mut self, inst: &Inst) -> Done {
        let [t0, ..] = self.vector_scratch();
        match *inst {
            Inst::V3 {
                op: op @ (V3Op::Zip1 | V3Op::Zip2),
                esz,
                lanes,
                vd,
                vn,
                vm,
            } => self.zip(op == V3Op::Zip2, esz, lanes, vd, vn, vm),
            Inst::V3 {
                op: op @ (V3Op::Uzp1 | V3Op::Uzp2),
                esz,
                lanes,
                vd,
                vn,
                vm,
            } => self.unzip(op == V3Op::Uzp2, esz, lanes, vd, vn, vm),
            Inst::V3 {
                op: op @ (V3Op::Trn1 | V3Op::Trn2),
                esz,
                lanes,
                vd,
                vn,
                vm,
            } => self.transpose(op == V3Op::Trn2, esz, lanes, vd, vn, vm),
            Inst::V2 {
                op: op @ (V2Op::Rev64 | V2Op::Rev32 | V2Op::Rev16),
                esz,
                lanes,
                vd,
                vn,
            } => {
                let group = match op {
                    V2Op::Rev64 => 8,
                    V2Op::Rev32 => 4,
                    _ => 2,
                };
                self.reverse(group, esz, lanes, vd, vn);
            }
            Inst::VDup {
                esz,
                lanes,
                vd,
                vn,
                idx,
            } => self.repeat(esz, lanes, vd, vn, idx),
            Inst::VDupGp { esz, q, vd, rn } => {
                let from = self.read(rn, RAX);
                let lanes = if q { Lanes::Full } else { Lanes::Low };
                let to = self.vector_target(vd, lanes, t0);
                let wide = if esz == Size::D {
                    Width::B64
                } else {
                    Width::B32
                };
                self.asm.vector_from(VMOVD, wide, t0, Xmm(0), from);
                self.vector1(of(PBROADCAST, esz), to, t0);
                self.vector_finish(vd, lanes, esz, to);
            }
            Inst::VIns {
                esz,
                vd,
                idx,
                vn,
                from,
            } => self.insert(esz, vd, idx, vn, from),
            Inst::VInsGp { esz, vd, idx, rn } => self.insert_general(esz, vd, idx, rn),
            Inst::VToGp {
                sf,
                signed,
                esz,
                rd,
                vn,
                idx,
            } => {
                let wide = if sf { Width::B64 } else { Width::B32 };
                self.lane_to_general(wide, signed, esz, rd, vn, idx);
            }
            Inst::VImm { op, q, vd, imm } => {
                let lanes = if q { Lanes::Full } else { Lanes::Low };
                let imm = splat(Size::D, imm);
                self.immediate(op, lanes, vd, imm);
            }
            Inst::VExt { q, vd, vn, vm, idx } => {
                let to = self.vector_dest(vd, t0);
                if q {
                    let high = self.vector_read(vm, t0);
                    let low = self.vector_operand(vn);
                    self.asm.vector_imm(VPALIGNR, to, high, low, idx);
                    self.vector_write(vd, to);
                } else {
                    let low = self.vector_read(vn, t0);
                    let high = self.vector_operand(vm);
                    self.asm.vector(VPUNPCKLQDQ, t0, low, high);
                    let mask = shuffle(|i| if i < 8 { i + idx } else { ZERO });
                    let mask = self.asm.constant(mask);
                    self.asm.vector(VPSHUFB, to, t0, mask);
                    self.vector_write_low(vd, Size::D, to);
                }
            }
            Inst::VTable {
                keep,
                q,
                regs,
                vd,
                vn,
                vm,
            } => {
                let lanes = if q { Lanes::Full } else { Lanes::Low };
                if self.avx512() && (keep || regs > 1) {
                    self.table_by_mask(keep, lanes, regs, vd, vn, vm);
                } else {
                    self.table(keep, lanes, regs, vd, vn, vm);
                }
            }
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    // ------------------------------------------------------------------ between two registers

    fn zip(&mut self, second: bool, esz: Size, lanes: Lanes, d: V, n: V, m: V) {
        let [t0, ..] = self.vector_scratch();
        let (a, b) = (self.vector_read(n, t0), self.vector_operand(m));
        if lanes == Lanes::Full {
            let to = self.vector_dest(d, t0);
            let op = of(if second { PUNPCKH } else { PUNPCKL }, esz);
            self.asm.vector(op, to, a, b);
            return self.vector_write(d, to);
        }
        self.asm.vector(of(PUNPCKL, esz), t0, a, b);
        if second {
            let to = self.vector_dest(d, t0);
            self.vector_shift(SRLDQ, to, t0, 8);
            self.vector_write_low(d, Size::D, to);
        } else {
            self.vector_end(d, Size::D, t0);
        }
    }

    /// Every other element of both.
    fn unzip(&mut self, odd: bool, esz: Size, lanes: Lanes, d: V, n: V, m: V) {
        let [t0, t1, _] = self.vector_scratch();
        let to = self.vector_dest(d, t0);
        let bytes = esz.bytes() as u8;
        let pick = |i: u8| (i / bytes * 2 + u8::from(odd)) * bytes + i % bytes;
        let (a, b) = (self.vector_read(n, t0), self.vector_operand(m));
        if lanes != Lanes::Full {
            self.asm.vector(VPUNPCKLQDQ, t0, a, b);
            let mask = shuffle(|i| if i < 8 { pick(i) } else { ZERO });
            let mask = self.asm.constant(mask);
            self.asm.vector(VPSHUFB, to, t0, mask);
            return self.vector_write_low(d, Size::D, to);
        }
        match esz {
            Size::D => {
                let op = if odd { VPUNPCKHQDQ } else { VPUNPCKLQDQ };
                self.asm.vector(op, to, a, b);
            }
            Size::S => {
                let pick = if odd { 0b1101_1101 } else { 0b1000_1000 };
                self.asm.vector_imm(VSHUFPS, to, a, b, pick);
            }
            _ if n == m => {
                let mask = self.asm.constant(shuffle(|i| pick(i & 7)));
                self.asm.vector(VPSHUFB, to, a, mask);
            }
            _ => {
                let wide = wider(esz);
                if odd {
                    self.vector_shift(of(PSRL, wide), t0, a, esz.bits() as u8);
                    let b = self.vector_read(m, t1);
                    self.vector_shift(of(PSRL, wide), t1, b, esz.bits() as u8);
                } else {
                    let mask = splat(wide, ones(esz));
                    self.vector_keep(t0, a.into(), mask);
                    self.vector_keep(t1, b, mask);
                }
                let pack = if esz == Size::B { VPACKUSWB } else { VPACKUSDW };
                self.asm.vector(pack, to, t0, t1);
            }
        }
        self.vector_write(d, to);
    }

    fn transpose(&mut self, odd: bool, esz: Size, lanes: Lanes, d: V, n: V, m: V) {
        let [t0, t1, _] = self.vector_scratch();
        let to = self.vector_target(d, lanes, t0);
        if esz == Size::D {
            let (a, b) = (self.vector_read(n, t0), self.vector_operand(m));
            let op = if odd { VPUNPCKHQDQ } else { VPUNPCKLQDQ };
            self.asm.vector(op, to, a, b);
            return self.vector_finish(d, lanes, esz, to);
        }
        // One moves by an element, and between its elements go the other's.
        let (moves, stays) = if odd { (n, m) } else { (m, n) };
        let wide = wider(esz);
        let table = if odd { PSRL } else { PSLL };
        let a = self.vector_read(moves, t1);
        self.vector_shift(of(table, wide), t1, a, esz.bits() as u8);
        let mask = if odd {
            ones(esz) << esz.bits()
        } else {
            ones(esz)
        };
        if self.avx512() {
            let b = self.vector_read(stays, t0);
            let mask = self.asm.constant(splat(wide, mask));
            // t1 | b & mask
            self.asm.vector_imm(VPTERNLOGQ, t1, b, mask, 0xf8);
            return self.vector_finish(d, lanes, esz, t1);
        }
        let b = self.vector_operand(stays);
        match esz {
            Size::B => {
                self.vector_keep(t0, b, splat(wide, mask));
                self.asm.vector(VPOR, to, t0, t1);
            }
            Size::H => {
                let from_b = if odd { 0b1010_1010 } else { 0b0101_0101 };
                self.asm.vector_imm(VPBLENDW, to, t1, b, from_b);
            }
            _ => {
                let from_b = if odd { 0b1010 } else { 0b0101 };
                self.asm.vector_imm(VPBLENDD, to, t1, b, from_b);
            }
        }
        self.vector_finish(d, lanes, esz, to);
    }

    /// The elements of each group of bytes in the other order.
    fn reverse(&mut self, group: u8, esz: Size, lanes: Lanes, d: V, n: V) {
        let [t0, ..] = self.vector_scratch();
        let to = self.vector_dest(d, t0);
        if esz == Size::S && lanes == Lanes::Full {
            let from = self.vector_operand(n);
            self.vector1_imm(VPSHUFD, to, from, 0b10_11_00_01);
            return self.vector_write(d, to);
        }
        let from = self.vector_read(n, t0);
        let bytes = esz.bytes() as u8;
        let mask = shuffle(|i| {
            let at = i % group;
            let last = group / bytes - 1;
            if i < 8 || lanes == Lanes::Full {
                i - at + (last - at / bytes) * bytes + at % bytes
            } else {
                ZERO
            }
        });
        let mask = self.asm.constant(mask);
        self.asm.vector(VPSHUFB, to, from, mask);
        let size = if lanes == Lanes::Full {
            Size::Q
        } else {
            Size::D
        };
        self.vector_write_low(d, size, to);
    }

    // ------------------------------------------------------------------ one lane

    /// `to` = one lane of a register in all lanes.
    pub(crate) fn spread_lane(&mut self, esz: Size, to: Xmm, from: V, lane: u8) {
        let bytes = esz.bytes() as u8;
        let Some(home) = self.vector_home(from) else {
            let slot = self.vector_part(from, lane * bytes);
            let slot = slot.unwrap_or(Self::vector_slot(from));
            return self.vector1(of(PBROADCAST, esz), to, slot);
        };
        match esz {
            Size::B | Size::H if lane == 0 => self.vector1(of(PBROADCAST, esz), to, home),
            Size::B | Size::H => {
                let mask = shuffle(|i| lane * bytes + i % bytes);
                let mask = self.asm.constant(mask);
                self.asm.vector(VPSHUFB, to, home, mask);
            }
            Size::S => self.vector1_imm(VPSHUFD, to, home, lane * 0b0101_0101),
            _ => {
                let halves = if lane == 0 { 0b0100_0100 } else { 0b1110_1110 };
                self.vector1_imm(VPSHUFD, to, home, halves);
            }
        }
    }

    /// DUP from a lane: to all lanes, or alone.
    fn repeat(&mut self, esz: Size, lanes: Lanes, d: V, n: V, lane: u8) {
        let [t0, ..] = self.vector_scratch();
        let to = self.vector_dest(d, t0);
        let bytes = esz.bytes() as u8;
        let size = match lanes {
            Lanes::Full => {
                self.spread_lane(esz, to, n, lane);
                return self.vector_write(d, to);
            }
            Lanes::Low => Size::D,
            Lanes::One => esz,
        };
        match (size, self.vector_part(n, lane * bytes)) {
            (Size::D, Some(slot)) if esz == Size::D => self.vector1(VMOVQ, to, slot),
            (Size::S, Some(slot)) => self.vector1(VMOVD, to, slot),
            _ => {
                let from = self.vector_read(n, t0);
                match (size, lane) {
                    (Size::D, 0) if esz == Size::D => self.vector1(VMOVQ, to, from),
                    (Size::D, _) if esz == Size::D => self.vector_shift(SRLDQ, to, from, 8),
                    (Size::S, _) => {
                        let pick = lane << 6 | 0b1110;
                        self.asm.vector_imm(VINSERTPS, to, from, from, pick);
                    }
                    _ => {
                        let mask = shuffle(|i| {
                            if i < size.bytes() as u8 {
                                lane * bytes + i % bytes
                            } else {
                                ZERO
                            }
                        });
                        let mask = self.asm.constant(mask);
                        self.asm.vector(VPSHUFB, to, from, mask);
                    }
                }
            }
        }
        self.vector_write_low(d, size, to);
    }

    /// INS from a lane.
    fn insert(&mut self, esz: Size, d: V, lane: u8, n: V, from: u8) {
        let bytes = esz.bytes() as u8;
        let from_slot = self.vector_part(n, from * bytes);
        if let Some(slot) = self.vector_part(d, lane * bytes) {
            // Into the vCPU: one store.
            match (from_slot, self.vector_home(n)) {
                (_, Some(home)) => match (esz, from) {
                    (Size::D, 0) => self.asm.vector_store(VMOVQ_STORE, slot, home),
                    (Size::D, _) => self.asm.vector_store(VMOVHPS_STORE, slot, home),
                    (Size::S, 0) => self.asm.vector_store(VMOVD_STORE, slot, home),
                    _ => {
                        let op = of([VPEXTRB, VPEXTRW, VPEXTRD], esz);
                        self.asm.vector_store_imm(op, slot, home, from);
                    }
                },
                (source, None) => {
                    let source = source.unwrap_or(slot);
                    self.asm.zero_extend(width(esz), RAX, source);
                    self.asm.store(width(esz), slot, RAX);
                }
            }
            return self.vector_is_now(d, Size::Q);
        }
        let [t0, ..] = self.vector_scratch();
        let home = self.vector_dest(d, t0);
        let source = from_slot.map_or(self.vector_operand(n), Vm::Mem);
        match (esz, source) {
            (Size::S, Vm::Reg(_)) => {
                let pick = from << 6 | lane << 4;
                self.asm.vector_imm(VINSERTPS, home, home, source, pick);
            }
            (Size::S, _) => self
                .asm
                .vector_imm(VINSERTPS, home, home, source, lane << 4),
            (Size::D, Vm::Reg(source)) => match (lane, from) {
                (0, 0) => self.asm.vector(VMOVSD, home, home, source),
                (0, _) => self.asm.vector(VPUNPCKHQDQ, home, source, home),
                (_, 0) => self.asm.vector(VPUNPCKLQDQ, home, home, source),
                _ => self.asm.vector_imm(VSHUFPD, home, home, source, 0b10),
            },
            (Size::D, _) => {
                let op = if lane == 0 { VMOVLPS } else { VMOVHPS };
                self.asm.vector(op, home, home, source);
            }
            (_, Vm::Reg(source)) if esz == Size::H && lane == from && home.0 | source.0 < 16 => {
                self.asm.vector_imm(VPBLENDW, home, home, source, 1 << lane);
            }
            (_, Vm::Reg(source)) => {
                self.lane_to_rax(esz, source, from);
                self.asm
                    .vector_imm(of([VPINSRB, VPINSRW], esz), home, home, Xmm(RAX.0), lane);
            }
            _ => {
                self.asm
                    .vector_imm(of([VPINSRB, VPINSRW], esz), home, home, source, lane);
            }
        }
        self.vector_is_now(d, Size::Q);
    }

    /// `eax` = a byte or 16 bits of a vector register, and zeros.
    fn lane_to_rax(&mut self, esz: Size, from: Xmm, lane: u8) {
        let op = of([VPEXTRB, VPEXTRW], esz);
        self.asm.general_from_lane(op, RAX, from, lane);
    }

    fn insert_general(&mut self, esz: Size, d: V, lane: u8, n: Reg) {
        let from = self.read(n, RAX);
        if let Some(slot) = self.vector_part(d, lane << esz.log2()) {
            self.asm.store(width(esz), slot, from);
        } else {
            let home = self.vector_dest(d, Xmm(0));
            let op = of([VPINSRB, VPINSRW, VPINSRD, VPINSRQ], esz);
            self.asm.vector_imm(op, home, home, Xmm(from.0), lane);
        }
        self.vector_is_now(d, Size::Q);
    }

    /// SMOV and UMOV.
    fn lane_to_general(&mut self, wide: Width, signed: bool, esz: Size, d: Reg, n: V, lane: u8) {
        let to = self.dest(d, RAX);
        let narrow = width(esz);
        match (self.vector_part(n, lane << esz.log2()), self.vector_home(n)) {
            (Some(slot), _) if signed => self.asm.sign_extend(wide, narrow, to, slot),
            (Some(slot), _) => self.asm.zero_extend(narrow, to, slot),
            (None, home) => {
                let home = home.unwrap_or(Xmm(0));
                match (esz, lane) {
                    (Size::S, 0) => {
                        self.asm.general_from_reg(VMOVD_STORE, Width::B32, to, home);
                    }
                    (Size::D, 0) => self.asm.low_half(to, home),
                    _ => {
                        let op = of([VPEXTRB, VPEXTRW, VPEXTRD, VPEXTRQ], esz);
                        self.asm.general_from_lane(op, to, home, lane);
                    }
                }
                if signed {
                    self.asm.sign_extend(wide, narrow, to, to);
                }
            }
        }
        self.write(d, to);
    }

    // ------------------------------------------------------------------ constants

    fn immediate(&mut self, op: VImmOp, lanes: Lanes, d: V, imm: u128) {
        let [t0, ..] = self.vector_scratch();
        let size = if lanes == Lanes::Full {
            Size::Q
        } else {
            Size::D
        };
        let covered = covered(lanes, Size::D);
        let to = self.vector_dest(d, t0);
        match op {
            VImmOp::Mov => self.vector_set(to, imm & covered),
            // The mask clears the upper half too.
            VImmOp::Bic => {
                let from = self.vector_operand(d);
                self.vector_keep(to, from, !imm & covered);
            }
            VImmOp::Orr => {
                let from = self.vector_read(d, t0);
                let to = self.vector_target(d, lanes, t0);
                let imm = self.asm.constant(imm);
                self.asm.vector(VPOR, to, from, imm);
                return self.vector_finish(d, lanes, Size::D, to);
            }
        }
        self.vector_write_low(d, size, to);
    }

    // ------------------------------------------------------------------ tables

    /// `to` = the indices, those from `size` on with bit 7 set, and the low four bits as they were:
    /// where bit 7 is set `VPSHUFB` gives 0, and else it looks at those four alone.
    fn indices(&mut self, to: Xmm, m: V, size: u8) {
        let add = self.asm.constant(splat(Size::B, u64::from(0x80 - size)));
        match self.vector_operand(m) {
            Vm::Reg(from) => self.asm.vector(VPADDUSB, to, from, add),
            from => {
                self.vector1(VMOVDQA, to, add);
                self.asm.vector(VPADDUSB, to, to, from);
            }
        }
    }

    /// TBL and, with `keep`, TBX.
    fn table(&mut self, keep: bool, lanes: Lanes, regs: u8, d: V, n: V, m: V) {
        let [t0, t1, t2] = self.vector_scratch();
        let nth = |i: u8| V((n.0 + i) % 32);
        if regs == 1 {
            let to = self.vector_target(d, lanes, t1);
            self.indices(t0, m, 16);
            let table = self.vector_read(n, t1);
            let found = if keep { t1 } else { to };
            self.asm.vector(VPSHUFB, found, table, t0);
            if keep {
                let old = self.vector_operand(d);
                self.vector_blend(Size::B, to, t1, old, t0);
            }
            return self.vector_finish(d, lanes, Size::B, to);
        }
        // Each register finds zeros for the indices that are not its own, so what they all find is or-ed. Its own are those below 16
        // once the bits of its number are flipped. A blend by the bits of the index is one instruction less, but on Intel's small cores
        // it is microcode, and three operations on the large ones that go with those.
        let flip = |number: u8| splat(Size::B, u64::from(number * 16));
        let others = self.asm.constant_twice(splat(Size::B, 0x70));
        if regs == 2 {
            self.indices(t0, m, 16);
            let table = self.vector_read(n, t1);
            self.asm.vector(VPSHUFB, t1, table, t0);
            let indices = self.vector_operand(m);
            self.vector_flip(t0, indices, flip(1));
            self.asm.vector(VPADDUSB, t0, t0, others);
            let table = self.vector_read(nth(1), t2);
            self.asm.vector(VPSHUFB, t0, table, t0);
            self.asm.vector(VPOR, t1, t1, t0);
        } else {
            // Two registers side by side in 256 bits.
            let indices = self.vector_operand(m);
            self.vector_flip(t0, indices, flip(1));
            let indices = self.vector_read(m, t1);
            self.asm.vector_imm(VINSERTI128, t0, indices, t0, 1);
            self.asm.vector(VPADDUSB.wide(), t1, t0, others);
            let low = self.vector_read(n, t2);
            let high = self.vector_operand(nth(1));
            self.asm.vector_imm(VINSERTI128, t2, low, high, 1);
            self.asm.vector(VPSHUFB.wide(), t1, t2, t1);
            let second = self.asm.constant_twice(flip(2));
            self.asm.vector(VPXOR.wide(), t0, t0, second);
            self.asm.vector(VPADDUSB.wide(), t0, t0, others);
            let low = self.vector_read(nth(2), t2);
            if regs == 4 {
                let high = self.vector_operand(nth(3));
                self.asm.vector_imm(VINSERTI128, t2, low, high, 1);
            } else {
                // Zeros above it: any instruction on 128 bits leaves them, so the load has too.
                self.asm.vector_copy(t2, low);
            }
            self.asm.vector(VPSHUFB.wide(), t0, t2, t0);
            self.asm.vector(VPOR.wide(), t0, t0, t1);
            self.asm.vector_into(VEXTRACTI128, t1, t0, Some(1));
            self.asm.vector(VPOR, t1, t1, t0);
        }
        if keep {
            self.indices(t0, m, regs * 16);
            let old = self.vector_operand(d);
            self.vector_blend(Size::B, t1, t1, old, t0);
        }
        self.vector_finish(d, lanes, Size::B, t1);
    }

    /// The same with AVX-512's lookups in two registers, for more than one or for TBX.
    fn table_by_mask(&mut self, keep: bool, lanes: Lanes, regs: u8, d: V, n: V, m: V) {
        let [t0, t1, t2] = self.vector_scratch();
        let nth = |i: u8| V((n.0 + i) % 32);
        let size = self.asm.constant(splat(Size::B, u64::from(regs * 16)));
        let indices = self.vector_read(m, t2);
        const LESS: u8 = 1;
        self.asm.vector_mask_imm(VPCMPUB, indices, size, LESS);
        let look_up = if keep {
            VPERMI2B
        } else {
            VPERMI2B.masked(Off::Zero)
        };
        let first = self.vector_read(n, t0);
        if regs == 1 {
            self.asm.vector(VPSHUFB, t2, first, indices);
        } else {
            let second = self.vector_operand(nth(1));
            self.asm.vector_copy(t2, indices);
            if regs == 2 {
                self.asm.vector(look_up, t2, first, second);
            } else {
                self.asm.vector_imm(VINSERTI128, t0, first, second, 1);
                let third = self.vector_read(nth(2), t1);
                let mut others = third;
                if regs == 4 {
                    let fourth = self.vector_operand(nth(3));
                    self.asm.vector_imm(VINSERTI128, t1, third, fourth, 1);
                    others = t1;
                }
                self.asm.vector(look_up.wide(), t2, t0, others);
            }
        }
        if keep {
            let old = self.vector_read(d, t0);
            let to = self.vector_target(d, lanes, t2);
            self.asm.vector(VPBLENDMB.masked(Off::Stays), to, old, t2);
            return self.vector_finish(d, lanes, Size::B, to);
        }
        self.vector_finish(d, lanes, Size::B, t2);
    }
}
