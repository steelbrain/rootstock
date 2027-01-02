//! Loads and stores of vector registers.
//!
//! A register is read or written in one access, and so is a pair of 64-bit ones, but for the stack
//! (docs/interfaces/rules.md, rule 9). Where an instruction has several accesses, the loaded values wait in
//! scratch registers until the last one is done.

use a64::{Addr, Inst, Post, Reg, Size, V, Wb};

use crate::asm::{Mem, RAX, RCX, RDX, Vm, Vop, Width, Xmm};
use crate::emit::{Done, Emitter, Uncovered};
use crate::memory::{above, is_stack};
use crate::vop::*;

use super::{ZERO, shuffle};

/// For `VPERMQ`: the two quadwords in the middle change places.
const MIDDLE_CHANGED: u8 = 0b11_01_10_00;

/// A shuffle of 512 bits.
fn four(from: impl Fn(u8) -> u8) -> [u128; 4] {
    [0, 16, 32, 48].map(|n| shuffle(|i| from(n + i)))
}

/// For a structure of so many registers: each one's bytes in 128 bits of their own.
fn apart(esz: Size, regs: u8) -> [u128; 4] {
    let bytes = esz.bytes() as u8;
    four(|i| (i % 16 / bytes * regs + i / 16) * bytes + i % bytes)
}

/// Of three registers' structures: which lanes of 32 bits in this block of 16 bytes are register `r`'s, as `VPBLENDD` takes them.
fn in_block(n: u8, r: u8) -> u8 {
    (0..4)
        .filter(|lane| (n * 4 + lane) % 3 == r)
        .map(|lane| 1 << lane)
        .sum()
}

/// The registers of a structure, whose numbers wrap from 31 to 0.
fn nth(first: V, n: u8) -> V {
    V((first.0 + n) % 32)
}

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn vector_memory(&mut self, inst: &Inst) -> Done {
        match *inst {
            Inst::VLoad { size, vt, addr } => {
                let place = self.place(addr);
                self.load_whole(size, vt, place.at);
                self.write_back(place);
            }
            Inst::VLoadLit { size, vt, off } => {
                let at = self.literal(off);
                self.load_whole(size, vt, at);
            }
            Inst::VStore { size, vt, addr } => {
                let place = self.place(addr);
                self.store_lane(size, 0, vt, place.at);
                self.write_back(place);
            }
            Inst::VLoadPair {
                size,
                vt,
                vt2,
                rn,
                wb,
                off,
                ..
            } => {
                let place = self.place(Addr::Imm { rn, wb, off });
                let off = if wb == Wb::Post { 0 } else { off };
                let whole = size == Size::D && self.loads_whole(rn, off, place.at);
                self.load_vector_pair(size, whole, vt, vt2, place.at)?;
                self.write_back(place);
            }
            Inst::VStorePair {
                size,
                vt,
                vt2,
                rn,
                wb,
                off,
                ..
            } => {
                let place = self.place(Addr::Imm { rn, wb, off });
                self.store_vector_pair(size, is_stack(rn), vt, vt2, place.at)?;
                self.write_back(place);
            }
            Inst::VMulti {
                load,
                esz,
                q,
                regs,
                interleave,
                vt,
                rn,
                post,
            } => {
                let at = self.structure(rn);
                match (load, interleave) {
                    (true, false) => self.load_registers(q, regs, vt, at),
                    (false, false) => self.store_registers(q, regs, vt, at),
                    (true, true) => self.load_structures(esz, q, regs, vt, at),
                    (false, true) => self.store_structures(esz, q, regs, vt, at),
                }
                self.step(rn, at, post, i32::from(regs) * if q { 16 } else { 8 });
            }
            Inst::VLane {
                load,
                esz,
                lane,
                regs,
                vt,
                rn,
                post,
            } => {
                let at = self.structure(rn);
                if load {
                    self.load_lanes(esz, lane, regs, vt, at);
                } else {
                    for n in 0..regs {
                        let at = above(at, offset(esz, n));
                        self.store_lane(esz, lane, nth(vt, n), at);
                    }
                }
                self.step(rn, at, post, offset(esz, regs));
            }
            Inst::VLoadDup {
                esz,
                q,
                regs,
                vt,
                rn,
                post,
            } => {
                let at = self.structure(rn);
                self.load_repeated(esz, q, regs, vt, at);
                self.step(rn, at, post, offset(esz, regs));
            }
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    // ------------------------------------------------------------------ one register

    /// `to` = `size` bytes and zeros above them. Uses `rax`.
    fn fetch(&mut self, size: Size, to: Xmm, at: Mem) {
        match size {
            Size::Q => self.asm.vector_load_all(to, at),
            Size::D => self.asm.vector(VMOVQ, to, Xmm(0), at),
            Size::S => self.asm.vector(VMOVD, to, Xmm(0), at),
            Size::B | Size::H => {
                self.asm.zero_extend(general(size), RAX, at);
                self.asm.vector_from(VMOVD, Width::B32, to, Xmm(0), RAX);
            }
        }
    }

    /// The register = `size` bytes and zeros above them.
    fn load_whole(&mut self, size: Size, vt: V, at: Mem) {
        let [t0, ..] = self.vector_scratch();
        let to = self.vector_dest(vt, t0);
        self.fetch(size, to, at);
        self.vector_write_low(vt, size, to);
    }

    /// Stores one element. Uses `rax`.
    fn store_lane(&mut self, size: Size, lane: u8, vt: V, at: Mem) {
        let Some(home) = self.vector_home(vt) else {
            let slot = above(Self::vector_slot(vt), offset(size, lane));
            if size == Size::Q {
                let [t0, ..] = self.vector_scratch();
                self.asm.vector_load(t0, slot);
                return self.asm.vector_store_all(at, t0);
            }
            self.asm.zero_extend(general(size), RAX, slot);
            return self.asm.store(general(size), at, RAX);
        };
        match (size, lane) {
            (Size::Q, _) => self.asm.vector_store_all(at, home),
            (Size::D, 0) => self.asm.vector_store(VMOVQ_STORE, at, home),
            (Size::D, _) => self.asm.vector_store(VMOVHPS_STORE, at, home),
            (Size::S, 0) => self.asm.vector_store(VMOVD_STORE, at, home),
            (Size::S, _) => self.asm.vector_store_imm(VPEXTRD, at, home, lane),
            (Size::H, _) => self.asm.vector_store_imm(VPEXTRW, at, home, lane),
            (Size::B, _) => self.asm.vector_store_imm(VPEXTRB, at, home, lane),
        }
    }

    // ------------------------------------------------------------------ pairs

    fn load_vector_pair(&mut self, size: Size, whole: bool, vt: V, vt2: V, at: Mem) -> Done {
        let [t0, t1, _] = self.vector_scratch();
        let first = self.vector_dest(vt, t0);
        let second = self.vector_dest(vt2, t1);
        match size {
            Size::S => {
                // The address is in `rcx` at most, as a pair has no index.
                self.asm.mov(Width::B64, RAX, at);
                self.asm.rorx(Width::B64, RDX, RAX, 32);
                self.asm.vector_from(VMOVD, Width::B32, first, Xmm(0), RAX);
                self.asm.vector_from(VMOVD, Width::B32, second, Xmm(0), RDX);
            }
            Size::D if whole => {
                self.asm.vector_load_all(t0, at);
                self.asm.vector_shift(VPSRLDQ_3, 3, second, t0, 8);
                self.vector_write_low(vt2, size, second);
                self.vector_end(vt, size, t0);
                return Ok(());
            }
            Size::D | Size::Q => {
                self.fetch(size, t0, at);
                self.fetch(size, second, above(at, size.bytes() as i32));
                self.vector_write_low(vt2, size, second);
                self.vector_write_low(vt, size, t0);
                return Ok(());
            }
            _ => return Err(Uncovered),
        }
        self.vector_write_low(vt, size, first);
        self.vector_write_low(vt2, size, second);
        Ok(())
    }

    fn store_vector_pair(&mut self, size: Size, stack: bool, vt: V, vt2: V, at: Mem) -> Done {
        let [t0, ..] = self.vector_scratch();
        let (join, store) = match size {
            Size::S => (VPUNPCKLDQ, VMOVQ_STORE),
            Size::D if !stack => (VPUNPCKLQDQ, VMOVDQU_STORE),
            Size::D => {
                self.store_lane(size, 0, vt, at);
                self.store_lane(size, 0, vt2, above(at, 8));
                return Ok(());
            }
            Size::Q => {
                self.store_two(vt, vt2, at);
                return Ok(());
            }
            _ => return Err(Uncovered),
        };
        let first = self.vector_read(vt, t0);
        let second = self.vector_operand(vt2);
        self.asm.vector(join, t0, first, second);
        self.asm.vector_store(store, at, t0);
        Ok(())
    }

    // ------------------------------------------------------------------ structures

    /// The address of a structure: the base, in its home or `rcx`.
    fn structure(&mut self, rn: Reg) -> Mem {
        self.place(Addr::Imm {
            rn,
            wb: Wb::No,
            off: 0,
        })
        .at
    }

    /// The write-back behind an access to a structure of `bytes`.
    fn step(&mut self, rn: Reg, at: Mem, post: Post, bytes: i32) {
        if post == Post::No {
            return;
        }
        let from = self.with_tag(rn, at.base, RCX);
        let to = if let Post::Reg(rm) = post {
            let by = self.read(rm, RDX);
            Mem::indexed(from, by, 0, 0)
        } else {
            Mem::at(from, bytes)
        };
        let base = self.dest(rn, RCX);
        self.asm.lea(Width::B64, base, to);
        self.write(rn, base);
    }

    /// A part of the vCPU's scratch words.
    pub(crate) fn waiting(n: u8) -> Mem {
        Mem::state(core::mem::offset_of!(state::Cpu, scratch) + 16 * usize::from(n))
    }

    /// Up to four registers one after the other, as they are in memory.
    fn load_registers(&mut self, q: bool, regs: u8, vt: V, at: Mem) {
        let size = if q { Size::Q } else { Size::D };
        let at = |n: u8| above(at, offset(size, n));
        let scratch = self.vector_scratch();
        let last = nth(vt, 3);
        // One more than there are scratch registers. The accesses keep their order, so that the lowest
        // address is the one that faults; so it is the first that waits, in memory.
        let waits = regs == 4 && self.new_vector_home(last).is_none();
        let mut targets = scratch;
        for (n, target) in (0..regs.min(3)).zip(&mut targets) {
            if n + 1 == regs {
                *target = self.vector_dest(nth(vt, n), *target);
            }
            self.fetch(size, *target, at(n));
            if waits && n == 0 {
                self.asm.vector_store_all(Self::waiting(0), scratch[0]);
            }
        }
        if regs == 4 {
            let target = self.vector_dest(last, scratch[0]);
            self.fetch(size, target, at(3));
            self.vector_write_low(last, size, target);
        }
        if waits {
            self.asm.vector_load_all(scratch[0], Self::waiting(0));
        }
        for (n, target) in (0..regs.min(3)).zip(targets) {
            self.vector_write_low(nth(vt, n), size, target);
        }
    }

    fn store_registers(&mut self, q: bool, regs: u8, vt: V, at: Mem) {
        let size = if q { Size::Q } else { Size::D };
        let mut done = 0;
        if q && regs >= 2 {
            // Once something is stored, the upper halves of the CPU's registers may be lost.
            self.store_two(vt, nth(vt, 1), at);
            done = 2;
        }
        for n in done..regs {
            self.store_lane(size, 0, nth(vt, n), above(at, offset(size, n)));
        }
    }

    /// LD2, LD3 and LD4: every `regs`th element to the same register.
    fn load_structures(&mut self, esz: Size, q: bool, regs: u8, vt: V, at: Mem) {
        let [t0, t1, t2] = self.vector_scratch();
        let bytes = esz.bytes() as u8;
        if q && self.in_one_go(esz, regs) {
            return self.load_in_one_go(esz, regs, vt, at);
        }
        if regs == 3 {
            return self.load_threes(esz, q, vt, at);
        }
        let blocks = if q { regs } else { regs / 2 };
        // Within each block, the elements of one register next to each other.
        let group = 16 / regs;
        let sorted = shuffle(|i| (i % group / bytes * regs + i / group) * bytes + i % bytes);
        let sort = esz != Size::D && group != bytes;
        if q && regs == 2 && esz != Size::D && self.avx512() {
            let [low, high, ..] = apart(esz, regs);
            let apart = self.asm.constant_pair([low, high]);
            self.vector1(VMOVUPS.wide(), t1, apart);
            self.asm.vector(VPERMB.wide(), t0, t1, at);
            self.upper_to(nth(vt, 1), t0);
            return self.vector_write(vt, t0);
        }
        if q {
            let sorted = sort.then_some(sorted);
            return self.load_whole_structures(esz, sorted, regs == 4, vt, at);
        }
        for n in 0..blocks {
            let to = if n == 0 { t0 } else { t1 };
            self.asm.vector_load_all(to, above(at, i32::from(n) * 16));
            if sort {
                let mask = self.asm.constant(sorted);
                self.asm.vector(VPSHUFB, to, to, mask);
            }
        }
        if blocks == 1 {
            // Two registers of 64 bits: the halves.
            let second = nth(vt, 1);
            let to = self.vector_dest(second, t1);
            self.asm.vector_shift(VPSRLDQ_3, 3, to, t0, 8);
            self.vector_write_low(second, Size::D, to);
            return self.vector_end(vt, Size::D, t0);
        }
        // Four registers of 64 bits, half of each in either block.
        self.asm.vector(VPUNPCKHDQ, t2, t0, t1);
        self.asm.vector(VPUNPCKLDQ, t0, t0, t1);
        for (r, from) in [(0, t0), (2, t2)] {
            let to = self.vector_dest(nth(vt, r + 1), t1);
            self.asm.vector_shift(VPSRLDQ_3, 3, to, from, 8);
            self.vector_write_low(nth(vt, r + 1), Size::D, to);
            self.vector_end(nth(vt, r), Size::D, from);
        }
    }

    /// LD3: of each block of 16 bytes that is in both halves of a register of the CPU, a shuffle takes one ARM register's bytes in
    /// one half and the next one's in the other.
    fn load_threes(&mut self, esz: Size, q: bool, vt: V, at: Mem) {
        if q && esz >= Size::S {
            return self.load_threes_by_blends(esz, vt, at);
        }
        let [t0, t1, t2] = self.vector_scratch();
        let bytes = esz.bytes() as u8;
        let size = if q { 16 } else { 8 };
        // Byte `i` of register `r`, if it is in this block.
        let place = |n: u8, r: u8, i: u8| {
            let from = (i / bytes * 3 + r) * bytes + i % bytes;
            let here = i < size && from / 16 == n;
            if here { from % 16 } else { ZERO }
        };
        if !q {
            // Two registers fit in a half. The last block is 8 bytes.
            for (n, load, to) in [(0, VBROADCASTI128, t0), (1, VPBROADCASTQ.wide(), t1)] {
                self.vector1(load, to, above(at, i32::from(n) * 16));
                let two = shuffle(|i| place(n, i / 8, i % 8));
                let masks = [two, shuffle(|i| place(n, 2, i))];
                let masks = self.asm.constant_pair(masks);
                self.asm.vector(VPSHUFB.wide(), to, to, masks);
            }
            self.asm.vector(VPOR.wide(), t0, t0, t1);
            self.asm.vector_into(VEXTRACTI128, t1, t0, Some(1));
            self.vector_write_low(nth(vt, 2), Size::D, t1);
            let to = self.vector_dest(nth(vt, 1), t1);
            self.asm.vector_shift(VPSRLDQ_3, 3, to, t0, 8);
            self.vector_write_low(nth(vt, 1), Size::D, to);
            return self.vector_end(vt, Size::D, t0);
        }
        let blocks = [0, 1, 2].map(|n| (n, above(at, i32::from(n) * 16)));
        for (n, block) in blocks {
            let to = if n == 0 { t0 } else { t1 };
            self.vector1(VBROADCASTI128, to, block);
            let masks = [0, 1].map(|r| shuffle(|i| place(n, r, i)));
            let masks = self.asm.constant_pair(masks);
            self.asm.vector(VPSHUFB.wide(), to, to, masks);
            if n != 0 {
                self.asm.vector(VPOR.wide(), t0, t0, t1);
            }
        }
        // The third register before the first one is written, as a load may fault.
        for (n, block) in blocks {
            let to = if n == 0 { t1 } else { t2 };
            self.asm.vector_load_all(to, block);
            let mask = self.asm.constant(shuffle(|i| place(n, 2, i)));
            self.asm.vector(VPSHUFB, to, to, mask);
            if n != 0 {
                self.asm.vector(VPOR, t1, t1, t2);
            }
        }
        self.upper_to(nth(vt, 1), t0);
        self.vector_write(vt, t0);
        self.vector_write(nth(vt, 2), t1);
    }

    /// LD3 of whole registers with elements of 32 or 64 bits. The elements of a register are in other places in each of the three
    /// blocks, so these can be laid over each other, and one shuffle puts them in order. All loads come before the first register is
    /// written, as one may fault.
    fn load_threes_by_blends(&mut self, esz: Size, vt: V, at: Mem) {
        let scratch @ [t0, t1, t2] = self.vector_scratch();
        let block = |n: u8| above(at, i32::from(n) * 16);
        // Of two registers in the CPU the values need no place to wait in, and the last one's can take a block's.
        let once = [0, 1].map(|r| self.vector_dest(nth(vt, r), t0) != t0) == [true; 2];
        if once {
            for (n, t) in (0..).zip(scratch) {
                self.asm.vector_load_all(t, block(n));
            }
        }
        let from = |n: u8| match n {
            _ if !once => Vm::Mem(block(n)),
            0 => t0.into(),
            1 => t1.into(),
            _ => t2.into(),
        };
        if !once {
            for (r, t) in (0..).zip(scratch) {
                let first = if esz == Size::D && r == 2 { 1 } else { 0 };
                self.asm.vector_load_all(t, block(first));
                self.lay_over(esz, r, t, t, from);
            }
        }
        for (r, waits) in (0..).zip(if once { [t0, t0, t1] } else { scratch }) {
            let register = nth(vt, r);
            let to = self.vector_dest(register, waits);
            let mut full = waits;
            if once {
                let first = if esz == Size::D && r == 2 { t1 } else { t0 };
                self.lay_over(esz, r, to, first, from);
                full = to;
            }
            if esz == Size::D {
                self.vector_write(register, full);
                continue;
            }
            self.sort_lanes(to, full, |j| (3 * j + r) % 4);
            self.vector_write(register, to);
        }
    }

    /// `to` = the elements of register `r` out of the three blocks, `first` being the first one that has any. Those of 64 bits
    /// are in order then.
    fn lay_over(&mut self, esz: Size, r: u8, to: Xmm, first: Xmm, block: impl Fn(u8) -> Vm) {
        if esz == Size::D {
            let (other, places) = [(1, 0b10), (2, 0b01), (2, 0b10)][usize::from(r)];
            return self
                .asm
                .vector_imm(VSHUFPD, to, first, block(other), places);
        }
        self.asm
            .vector_imm(VPBLENDD, to, first, block(1), in_block(1, r));
        self.asm
            .vector_imm(VPBLENDD, to, to, block(2), in_block(2, r));
    }

    /// ST3, the same the other way round.
    fn store_threes_by_blends(&mut self, esz: Size, vt: V, at: Mem) {
        let [t0, t1, t2] = self.vector_scratch();
        let block = |n: u8| above(at, i32::from(n) * 16);
        if esz == Size::D {
            self.interleave(VPUNPCKLQDQ, t0, vt, nth(vt, 1));
            let third = self.vector_read(nth(vt, 2), t1);
            let first = self.vector_operand(vt);
            self.asm.vector_imm(VSHUFPD, t1, third, first, 0b10);
            self.interleave(VPUNPCKHQDQ, t2, nth(vt, 1), nth(vt, 2));
            for (n, t) in (0..).zip([t0, t1, t2]) {
                self.asm.vector_store_all(block(n), t);
            }
            return;
        }
        // 3 times 3 is 1 more than two times 4.
        let place = |r: u8| move |lane: u8| 3 * (lane + 4 - r) % 4;
        for (r, t) in (0..).zip([t0, t1]) {
            let from = self.vector_operand(nth(vt, r));
            self.sort_lanes(t, from, place(r));
        }
        for n in 0..3 {
            let from = self.vector_operand(nth(vt, 2));
            self.sort_lanes(t2, from, place(2));
            for (r, t) in (0..).zip([t0, t1]) {
                let theirs = in_block(n, r);
                self.asm.vector_imm(VPBLENDD, t2, t2, t, theirs);
            }
            self.asm.vector_store_all(block(n), t2);
        }
    }

    /// `to` = the lanes of 32 bits in another order.
    fn sort_lanes(&mut self, to: Xmm, from: impl Into<Vm>, place: impl Fn(u8) -> u8) {
        let places = (0..4).map(|lane| place(lane) << (2 * lane)).sum();
        self.vector1_imm(VPSHUFD, to, from, places);
    }

    /// LD2 and LD4 of whole registers, by 256 bits. `sorted` puts the elements of one register next to
    /// each other within 128 bits, if they are not already.
    fn load_whole_structures(
        &mut self,
        esz: Size,
        sorted: Option<u128>,
        four: bool,
        vt: V,
        at: Mem,
    ) {
        let [t0, t1, t2] = self.vector_scratch();
        for (n, to) in (0..if four { 2 } else { 1 }).zip([t0, t1]) {
            self.vector1(VMOVUPS.wide(), to, above(at, n * 32));
            if let Some(sorted) = sorted {
                let mask = self.asm.constant_twice(sorted);
                self.asm.vector(VPSHUFB.wide(), to, to, mask);
            }
            if !four || esz != Size::D {
                self.vector1_imm(VPERMQ, to, to, MIDDLE_CHANGED);
            }
        }
        if !four {
            self.upper_to(nth(vt, 1), t0);
            return self.vector_write(vt, t0);
        }
        // The first and third register, and the others.
        if esz == Size::D {
            self.asm.vector(VPUNPCKLQDQ.wide(), t2, t0, t1);
            self.asm.vector(VPUNPCKHQDQ.wide(), t1, t0, t1);
        } else {
            self.asm.vector_imm(VSHUFPS.wide(), t2, t0, t1, 0b1000_1000);
            self.asm.vector_imm(VSHUFPS.wide(), t1, t0, t1, 0b1101_1101);
        }
        // Both upper halves, before the first register changes.
        self.asm.vector_into(VEXTRACTI128, t0, t2, Some(1));
        self.upper_to(nth(vt, 3), t1);
        for (r, from) in (0..).zip([t2, t1, t0]) {
            self.vector_write(nth(vt, r), from);
        }
    }

    /// The register = the upper half of `from`.
    fn upper_to(&mut self, register: V, from: Xmm) {
        self.part_to(VEXTRACTI128, 1, register, from);
    }

    /// The register = these 128 bits of `from`.
    fn part_to(&mut self, extract: Vop, part: u8, register: V, from: Xmm) {
        match self.vector_home(register) {
            Some(home) => self.asm.vector_into(extract, home, from, Some(part)),
            None => {
                let slot = Self::vector_slot(register);
                self.asm.vector_store_imm(extract, slot, from, part);
            }
        }
        self.vector_is_now(register, Size::Q);
    }

    /// Whether one shuffle of 512 bits does a structure of whole registers. Elements of 64 bits need as few instructions
    /// without it, and no constant. Four registers of 32 bits an element are more of them without it, but each does its work
    /// in fewer cycles: on Zen 4 LD4 took 2.7 of them, and 3.9 by the one shuffle.
    fn in_one_go(&self, esz: Size, regs: u8) -> bool {
        let is_small = esz < Size::S || regs == 3 && esz == Size::S;
        regs > 2 && is_small && self.avx512()
    }

    /// LD3 and LD4 of whole registers, by 512 bits.
    fn load_in_one_go(&mut self, esz: Size, regs: u8, vt: V, at: Mem) {
        let [t0, t1, t2] = self.vector_scratch();
        let apart = self.asm.constant_four(apart(esz, regs));
        if regs == 4 {
            self.vector1(VMOVUPS.widest(), t1, apart);
            self.asm.vector(VPERMB.widest(), t0, t1, at);
        } else {
            self.vector1(VMOVUPS.wide(), t0, at);
            let last = above(at, 32);
            self.asm.vector_imm(VINSERTI128.widest(), t0, t0, last, 2);
            self.vector1(VMOVUPS.widest(), t1, apart);
            self.asm.vector(VPERMB.widest(), t0, t1, t0);
        }
        // All upper parts, before the first register changes.
        let extract = VEXTRACTI128.widest();
        self.asm.vector_into(VEXTRACTI128, t1, t0, Some(1));
        if regs == 4 {
            self.asm.vector_into(extract, t2, t0, Some(2));
        }
        self.part_to(extract, regs - 1, nth(vt, regs - 1), t0);
        for (r, from) in (0..regs - 1).zip([t0, t1, t2]) {
            self.vector_write(nth(vt, r), from);
        }
    }

    /// ST3 and ST4 of whole registers, by 512 bits.
    fn store_in_one_go(&mut self, esz: Size, regs: u8, vt: V, at: Mem) {
        let [t0, t1, _] = self.vector_scratch();
        let bytes = esz.bytes() as u8;
        let first = self.vector_read(vt, t0);
        let second = self.vector_operand(nth(vt, 1));
        self.asm.vector_imm(VINSERTI128, t0, first, second, 1);
        let third = nth(vt, 2);
        if regs == 4 {
            let third = self.vector_read(third, t1);
            let fourth = self.vector_operand(nth(vt, 3));
            self.asm.vector_imm(VINSERTI128, t1, third, fourth, 1);
            self.asm.vector_imm(VINSERTI64X4.widest(), t0, t0, t1, 1);
        } else {
            let third = self.vector_operand(third);
            self.asm.vector_imm(VINSERTI128.widest(), t0, t0, third, 2);
        }
        let together = four(|i| {
            let element = i / bytes;
            (element % regs * 16 + element / regs * bytes + i % bytes) % 64
        });
        let together = self.asm.constant_four(together);
        self.vector1(VMOVUPS.widest(), t1, together);
        self.asm.vector(VPERMB.widest(), t0, t1, t0);
        if regs == 4 {
            return self.asm.vector_store(VMOVUPS_STORE.widest(), at, t0);
        }
        // Once something is stored, the upper parts of the CPU's registers may be lost.
        let extract = VEXTRACTI128.widest();
        self.asm.vector_into(extract, t1, t0, Some(2));
        self.asm.vector_store(VMOVUPS_STORE.wide(), at, t0);
        self.asm.vector_store_all(above(at, 32), t1);
    }

    /// ST2, ST3 and ST4.
    fn store_structures(&mut self, esz: Size, q: bool, regs: u8, vt: V, at: Mem) {
        let [t0, t1, t2] = self.vector_scratch();
        let block = |n: u8| above(at, i32::from(n) * 16);
        if q && self.in_one_go(esz, regs) {
            return self.store_in_one_go(esz, regs, vt, at);
        }
        if regs == 3 && q && esz >= Size::S {
            return self.store_threes_by_blends(esz, vt, at);
        }
        if regs == 3 {
            let bytes = esz.bytes() as u8;
            let blocks = if q { 3 } else { 2 };
            for n in 0..blocks {
                for r in 0..3 {
                    // Byte `i` of the block is a byte of this register, or not.
                    let mask = shuffle(|i| {
                        let element = (n * 16 + i) / bytes;
                        let here = element % 3 == r;
                        // Of the last half block, whatever.
                        let from = (element / 3 * bytes + i % bytes) % 16;
                        if here { from } else { ZERO }
                    });
                    let to = if r == 0 { t0 } else { t1 };
                    let from = self.vector_read(nth(vt, r), to);
                    let mask = self.asm.constant(mask);
                    self.asm.vector(VPSHUFB, to, from, mask);
                    if r != 0 {
                        self.asm.vector(VPOR, t0, t0, t1);
                    }
                }
                let half = !q && n == 1;
                let store = if half { VMOVQ_STORE } else { VMOVDQU_STORE };
                self.asm.vector_store(store, block(n), t0);
            }
            return;
        }
        if q && regs == 4 {
            return self.store_whole_structures(esz, vt, at);
        }
        let low = [VPUNPCKLBW, VPUNPCKLWD, VPUNPCKLDQ, VPUNPCKLQDQ][esz as usize % 4];
        let high = [VPUNPCKHBW, VPUNPCKHWD, VPUNPCKHDQ, VPUNPCKHQDQ][esz as usize % 4];
        if regs == 2 {
            self.interleave(low, t0, vt, nth(vt, 1));
            if q {
                self.interleave(high, t1, vt, nth(vt, 1));
                return self.store_both(at, t0, t1);
            }
            return self.asm.vector_store_all(at, t0);
        }
        // The first with the third and the second with the fourth, then these.
        self.interleave(low, t0, vt, nth(vt, 2));
        self.interleave(low, t1, nth(vt, 1), nth(vt, 3));
        self.asm.vector(high, t2, t0, t1);
        self.asm.vector(low, t0, t0, t1);
        self.store_both(at, t0, t2);
    }

    /// ST4 of whole registers, by 256 bits.
    fn store_whole_structures(&mut self, esz: Size, vt: V, at: Mem) {
        let [t0, t1, t2] = self.vector_scratch();
        // The first and third register, and the others.
        for (n, to) in (0..).zip([t0, t1]) {
            let first = self.vector_read(nth(vt, n), to);
            let second = self.vector_operand(nth(vt, n + 2));
            self.asm.vector_imm(VINSERTI128, to, first, second, 1);
        }
        let (low, high) = if esz == Size::D {
            (VPUNPCKLQDQ, VPUNPCKHQDQ)
        } else {
            (VPUNPCKLDQ, VPUNPCKHDQ)
        };
        self.asm.vector(low.wide(), t2, t0, t1);
        self.asm.vector(high.wide(), t0, t0, t1);
        let bytes = esz.bytes() as u8;
        for from in [t2, t0] {
            if esz != Size::D {
                self.vector1_imm(VPERMQ, from, from, MIDDLE_CHANGED);
            }
            if esz < Size::S {
                // Within each block, 32 bits of each register are next to each other.
                let mask = shuffle(|i| {
                    let element = i / bytes;
                    (element % 4) * 4 + element / 4 * bytes + i % bytes
                });
                let mask = self.asm.constant_twice(mask);
                self.asm.vector(VPSHUFB.wide(), from, from, mask);
            }
        }
        // Once something is stored, the upper halves of the CPU's registers may be lost.
        self.asm.vector_into(VEXTRACTI128, t1, t0, Some(1));
        self.asm.vector_store(VMOVUPS_STORE.wide(), at, t2);
        self.asm.vector_store_all(above(at, 32), t0);
        self.asm.vector_store_all(above(at, 48), t1);
    }

    fn store_two(&mut self, first: V, second: V, at: Mem) {
        let [t0, ..] = self.vector_scratch();
        let first = self.vector_read(first, t0);
        let second = self.vector_operand(second);
        self.store_both(at, first, second);
    }

    /// Stores two registers side by side, in one access: CPUs do as many stores of 256 bits in a cycle as
    /// of 128, or almost.
    fn store_both(&mut self, at: Mem, first: Xmm, second: impl Into<Vm>) {
        let [t0, ..] = self.vector_scratch();
        self.asm.vector_imm(VINSERTI128, t0, first, second, 1);
        self.asm.vector_store(VMOVUPS_STORE.wide(), at, t0);
    }

    fn interleave(&mut self, op: Vop, to: Xmm, a: V, b: V) {
        let a = self.vector_read(a, to);
        let b = self.vector_operand(b);
        self.asm.vector(op, to, a, b);
    }

    // ------------------------------------------------------------------ single elements

    /// LD1 to LD4 of one lane: the others stay.
    fn load_lanes(&mut self, esz: Size, lane: u8, regs: u8, vt: V, at: Mem) {
        let scratch = self.vector_scratch();
        for (n, wait) in (0..regs - 1).zip(scratch) {
            self.fetch(esz, wait, above(at, offset(esz, n)));
        }
        // The last access writes its register at once.
        let last = nth(vt, regs - 1);
        let from = above(at, offset(esz, regs - 1));
        match self.vector_home(last) {
            Some(home) => {
                self.insert_lane(esz, lane, home, Vm::Mem(from));
                self.vector_write(last, home);
            }
            None => {
                self.asm.zero_extend(general(esz), RAX, from);
                let slot = above(Self::vector_slot(last), offset(esz, lane));
                self.asm.store(general(esz), slot, RAX);
                self.vector_is_now(last, Size::Q);
            }
        }
        for (n, wait) in (0..regs - 1).zip(scratch) {
            let register = nth(vt, n);
            match self.vector_home(register) {
                Some(home) => {
                    self.insert_lane(esz, lane, home, Vm::Reg(wait));
                    self.vector_write(register, home);
                }
                None => {
                    let slot = above(Self::vector_slot(register), offset(esz, lane));
                    self.store_lowest(esz, slot, wait);
                    self.vector_is_now(register, Size::Q);
                }
            }
        }
    }

    fn store_lowest(&mut self, esz: Size, to: Mem, from: Xmm) {
        match esz {
            Size::B => self.asm.vector_store_imm(VPEXTRB, to, from, 0),
            Size::H => self.asm.vector_store_imm(VPEXTRW, to, from, 0),
            Size::S => self.asm.vector_store(VMOVD_STORE, to, from),
            Size::D => self.asm.vector_store(VMOVQ_STORE, to, from),
            Size::Q => self.asm.vector_store_all(to, from),
        }
    }

    /// Lane `lane` of `to` = memory, or the lowest element of a register. Uses `rax`.
    fn insert_lane(&mut self, esz: Size, lane: u8, to: Xmm, from: Vm) {
        let (insert, width) = match esz {
            Size::B => (VPINSRB, Width::B32),
            Size::H => (VPINSRW, Width::B32),
            Size::S => return self.asm.vector_imm(VINSERTPS, to, to, from, lane << 4),
            _ => {
                let op = match (lane, from) {
                    (0, Vm::Reg(_)) => VMOVSD,
                    (0, _) => VMOVLPS,
                    (_, Vm::Reg(_)) => VPUNPCKLQDQ,
                    _ => VMOVHPS,
                };
                return self.asm.vector(op, to, to, from);
            }
        };
        let from = match from {
            Vm::Reg(register) => {
                self.asm.general_from_reg(VMOVD_STORE, width, RAX, register);
                Vm::Reg(Xmm(RAX.0))
            }
            from => from,
        };
        self.asm.vector_imm(insert, to, to, from, lane);
    }

    /// LD1R to LD4R: each element to all lanes of its register.
    fn load_repeated(&mut self, esz: Size, q: bool, regs: u8, vt: V, at: Mem) {
        let (broadcast, whole) = match esz {
            Size::B => (VPBROADCASTB, Size::Q),
            Size::H => (VPBROADCASTW, Size::Q),
            Size::S => (VPBROADCASTD, Size::Q),
            // The lower half alone is a plain load.
            _ if !q => (VMOVQ, Size::D),
            _ => (VPBROADCASTQ, Size::Q),
        };
        let size = if q { Size::Q } else { Size::D };
        let scratch = self.vector_scratch();
        let last = nth(vt, regs - 1);
        let from = |n: u8| above(at, offset(esz, n));
        for (n, wait) in (0..regs - 1).zip(scratch) {
            self.asm.vector(broadcast, wait, Xmm(0), from(n));
        }
        let home = self.vector_home(last);
        match home {
            Some(home) => self.asm.vector(broadcast, home, Xmm(0), from(regs - 1)),
            None => self.asm.zero_extend(general(esz), RAX, from(regs - 1)),
        }
        let mut write = |n: u8, value: Xmm| {
            if whole == size {
                self.vector_write_low(nth(vt, n), size, value);
            } else {
                self.vector_end(nth(vt, n), size, value);
            }
        };
        for (n, wait) in (0..regs - 1).zip(scratch) {
            write(n, wait);
        }
        if let Some(home) = home {
            return write(regs - 1, home);
        }
        let [t0, ..] = scratch;
        self.asm.low_from(t0, RAX);
        if whole == Size::Q {
            self.asm.vector(broadcast, t0, Xmm(0), t0);
        }
        if whole == size {
            self.vector_write_low(last, size, t0);
        } else {
            self.vector_end(last, size, t0);
        }
    }
}

/// `n` elements in bytes.
fn offset(esz: Size, n: u8) -> i32 {
    i32::from(n) * esz.bytes() as i32
}

/// A general register's width for an element, which has at most 64 bits.
fn general(size: Size) -> Width {
    match size {
        Size::B => Width::B8,
        Size::H => Width::B16,
        Size::S => Width::B32,
        Size::D | Size::Q => Width::B64,
    }
}

#[cfg(test)]
mod tests {
    use state::{Features, Plan};
    use unit::{Ctx, NoPeek, Unit, Words};

    use crate::{Request, translate};

    /// How many bytes of code this word has, with its constants and all.
    fn length(word: u32, features: Features) -> usize {
        let mut unit = Unit::default();
        let request = Request {
            words: &[word],
            entry: 0,
            ctx: Ctx::default(),
            tagged: &[],
            ends: &Words::NONE,
            splits: &Words::NONE,
            plan: &Plan::new(features),
            limit: 1,
        };
        translate(&request, &mut NoPeek, &mut unit);
        unit.code.len()
    }

    #[test]
    fn three_registers_of_structures_take_few_shuffles() {
        // LD3 and ST3 of v0 to v2, at x0.
        for op in [0x4c40_4000, 0x4c00_4000] {
            let [bytes, single, double] =
                [0, 2, 3].map(|esz| length(op | esz << 10, Features::default()));
            assert!(
                single.max(double) * 2 < bytes,
                "{single}, {double} and {bytes} bytes"
            );
            // One of 512 bits.
            let one = length(op, Features::AVX512);
            assert!(one * 3 < bytes * 2, "{one} and {bytes} bytes");
        }
    }
}
