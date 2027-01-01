//! Atomic instructions, and pairs of a load-exclusive and a store-exclusive.
//!
//! **Exclusives.** The load notes its address and what it read, in `Cpu.excl_addr` and `excl_val`. The
//! store is a compare-and-exchange with that value, and so fails if memory holds another one. If others
//! wrote there and then put the old value back, it succeeds: where the vCPU has accessed nothing else in between, nobody can
//! tell that from a load right before the store, behind all that the others did. ARM's own would fail and be tried again.
//!
//! It does tell if there was another access: whoever takes the first node off a list loads that node's `next` in between, which is
//! out of date once others have taken two nodes and put the first one back. So where [anything is left](crate::region) of such a load as
//! the store comes, or a store or a call comes between, the unit notes in `excl_addr` that something [came between](Cpu::BETWEEN), and so
//! does whatever leaves the unit there, as no other unit knows of the load. Then the address is no longer the store's, and the store is
//! done by hand: docs/interfaces.md, "Exclusives". The others keep their code, those among them that load something only to decide whether
//! to store.
//!
//! An x86 instruction with `lock`, and `xchg`, is one step that no access before or after it passes. So
//! acquire and release ask for nothing more, and the forms without them get it too.

use core::mem::offset_of;

use a64::{AtomicOp, Fill, Inst, Reg, Size};
use state::Cpu;

use crate::asm::{Alu, Asm, Cc, Gpr, Mem, RAX, RCX, RDX, Width, Xmm};
use crate::emit::{Away, Done, Emitter, Uncovered};
use crate::memory::width;

/// What `cmpxchg16b` takes beside the scratch registers.
const RBX: Gpr = Gpr(3);
/// A second register to free, for an address.
const RSI: Gpr = Gpr(6);

/// Where the last load-exclusive was, and what it read.
const ADDRESS: Mem = Mem::state(offset_of!(Cpu, excl_addr));
const READ: Mem = Mem::state(offset_of!(Cpu, excl_val));
const READ_HIGH: Mem = Mem::state(offset_of!(Cpu, excl_val) + 8);

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn atomics(&mut self, inst: &Inst) -> Done {
        match *inst {
            Inst::Atomic {
                op,
                size,
                rs,
                rt,
                rn,
                ..
            } => {
                let w = width(size)?;
                let base = self.asked_base(rn, RCX);
                self.fault_across_16(size.bytes(), base);
                self.atomic(op, w, rs, rt, Mem::at(base, 0));
            }
            Inst::Cas {
                size, rs, rt, rn, ..
            } => {
                let w = width(size)?;
                let base = self.asked_base(rn, RCX);
                self.fault_across_16(size.bytes(), base);
                // Without its upper half for 32 bits, as `eax` is written only where they differ.
                let compared = if w == Width::B64 { w } else { Width::B32 };
                self.copy(compared, RAX, rs);
                let new = self.read(rt, RDX);
                self.asm.lock_cmpxchg(w, Mem::at(base, 0), new);
                self.write_narrow(w, rs, RAX);
            }
            Inst::CasPair {
                size: Size::S,
                rs,
                rt,
                rn,
                ..
            } => {
                let base = self.asked_base(rn, RCX);
                self.fault_across_16(8, base);
                self.join(RAX, rs, after(rs));
                self.join(RDX, rt, after(rt));
                self.asm.lock_cmpxchg(Width::B64, Mem::at(base, 0), RDX);
                self.write_words(Fill::Zero, rs, after(rs));
            }
            Inst::CasPair {
                size: Size::D,
                rs,
                rt,
                rn,
                ..
            } => {
                let base = self.free_for_16_bytes(rn);
                self.copy(Width::B64, RAX, rs);
                self.copy(Width::B64, RDX, after(rs));
                self.copy(Width::B64, RBX, rt);
                self.copy(Width::B64, RCX, after(rt));
                self.asm.lock_cmpxchg16b(Mem::at(base, 0));
                self.write(rs, RAX);
                self.write(after(rs), RDX);
                self.put_back();
            }
            Inst::LoadEx { size, rt, rn, .. } => {
                let w = width(size)?;
                let base = self.asked_base(rn, RCX);
                self.fault_across_16(size.bytes(), base);
                self.asm.zero_extend(w, RAX, Mem::at(base, 0));
                self.asm.store(Width::B64, READ, RAX);
                self.note_address(rn, base);
                self.write(rt, RAX);
            }
            Inst::LoadExPair {
                size: Size::S,
                rt,
                rt2,
                rn,
                ..
            } => {
                let base = self.asked_base(rn, RCX);
                self.fault_across_16(8, base);
                self.asm.mov(Width::B64, RAX, Mem::at(base, 0));
                self.asm.store(Width::B64, READ, RAX);
                self.note_address(rn, base);
                self.write_words(Fill::Zero, rt, rt2);
            }
            Inst::LoadExPair {
                size: Size::D,
                rt,
                rt2,
                rn,
                ..
            } => {
                let base = self.asked_base(rn, RCX);
                let [both, ..] = self.plan.vector_scratch().map(Xmm);
                // Faults where the address is not aligned, as ARM does.
                self.asm.vector_load(both, Mem::at(base, 0));
                self.asm.vector_store_all(READ, both);
                self.note_address(rn, base);
                self.asm.low_half(RAX, both);
                self.asm.high_half(RDX, both);
                self.write(rt, RAX);
                self.write(rt2, RDX);
            }
            Inst::StoreEx {
                size, rs, rt, rn, ..
            } => {
                let w = width(size)?;
                let base = self.asked_base(rn, RCX);
                self.fault_across_16(size.bytes(), base);
                let new = self.read(rt, RDX);
                self.store_exclusive(rs, rn, base, size.bytes(), |asm, at| {
                    asm.lock_cmpxchg(w, at, new);
                });
            }
            Inst::StoreExPair {
                size: Size::S,
                rs,
                rt,
                rt2,
                rn,
                ..
            } => {
                let base = self.asked_base(rn, RCX);
                self.fault_across_16(8, base);
                self.join(RDX, rt, rt2);
                self.store_exclusive(rs, rn, base, 8, |asm, at| {
                    asm.lock_cmpxchg(Width::B64, at, RDX);
                });
            }
            Inst::StoreExPair {
                size: Size::D,
                rs,
                rt,
                rt2,
                rn,
                ..
            } => {
                let base = self.free_for_16_bytes(rn);
                self.asm.mov(Width::B64, RDX, READ_HIGH);
                self.copy(Width::B64, RBX, rt);
                self.copy(Width::B64, RCX, rt2);
                self.store_exclusive(rs, rn, base, 16, Asm::lock_cmpxchg16b);
                self.put_back();
            }
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    /// Notes where a load-exclusive was, by all of `rn` with its tag: the store-exclusive may be another unit's,
    /// or done by hand, and compares that. The last use of `base`.
    fn note_address(&mut self, rn: Reg, base: Gpr) {
        let named = self.with_tag(rn, base, RCX);
        self.asm.store(Width::B64, ADDRESS, named);
    }

    /// `rs` = whether another address was read last, or `exchange` found another value than the one in
    /// `rax`, which it leaves in ZF. It is for `bytes` bytes.
    fn store_exclusive(
        &mut self,
        rs: Reg,
        rn: Reg,
        base: Gpr,
        bytes: u32,
        exchange: impl FnOnce(&mut Asm, Mem),
    ) {
        let at = Mem::at(base, 0);
        let named = self.with_tag(rn, base, RAX);
        self.asm.alu_to(Width::B64, Alu::Cmp, ADDRESS, named);
        self.asm.mov(Width::B64, RAX, READ);
        let other = self.asm.skip_if(Cc::Ne);
        exchange(&mut self.asm, at);
        self.asm.set(Cc::Ne, RAX);
        self.asm.zero_extend(Width::B8, RAX, RAX);
        let done = self.asm.skip();
        self.asm.land(other);
        let byte = Mem::state(offset_of!(Cpu, excl_addr) + Cpu::BETWEEN_AT);
        self.asm
            .alu_imm(Width::B8, Alu::Cmp, byte, i32::from(Cpu::BETWEEN));
        self.by_hand_if_other(Cc::E);
        // Stores what is there already: it faults where the store would, as ARM CPUs do here too.
        if bytes == 16 {
            self.fault_unaligned(base);
        }
        self.asm.mov_imm(RAX, 0);
        self.asm.lock_alu(Width::B8, Alu::Or, at, RAX);
        self.asm.mov_imm(RAX, 1);
        self.asm.land(done);
        self.asm.store_imm(Width::B64, ADDRESS, -1);
        self.write(rs, RAX);
    }

    fn atomic(&mut self, op: AtomicOp, w: Width, rs: Reg, rt: Reg, at: Mem) {
        use AtomicOp::{Add, Clr, Eor, Set, Swp};
        match op {
            Swp => {
                self.copy(Width::B64, RDX, rs);
                self.asm.xchg(w, at, RDX);
            }
            Add | Clr | Eor | Set if rt == Reg::ZR => {
                let (op, from) = match op {
                    Add => (Alu::Add, self.read(rs, RDX)),
                    Eor => (Alu::Xor, self.read(rs, RDX)),
                    Set => (Alu::Or, self.read(rs, RDX)),
                    _ => {
                        self.copy(Width::B64, RDX, rs);
                        self.asm.not(Width::B64, RDX);
                        (Alu::And, RDX)
                    }
                };
                self.asm.lock_alu(w, op, at, from);
            }
            Add => {
                self.copy(Width::B64, RDX, rs);
                self.asm.lock_xadd(w, at, RDX);
            }
            // Zero changes nothing in memory with these either.
            Clr | Eor | Set if rs == Reg::ZR => {
                self.asm.mov_imm(RDX, 0);
                self.asm.lock_xadd(w, at, RDX);
            }
            _ => {
                self.retry(op, w, rs, at);
                return self.write_narrow(w, rt, RAX);
            }
        }
        self.write_narrow(w, rt, RDX);
    }

    /// `rax` = what was in memory before the operation, in its lowest `w` bits. For what x86 has no
    /// instruction for that gives the old value: it is computed from a value read before, and stored if
    /// that is still there.
    fn retry(&mut self, op: AtomicOp, w: Width, rs: Reg, at: Mem) {
        let wide = if w == Width::B64 { w } else { Width::B32 };
        let extends = w != wide;
        self.asm.zero_extend(w, RAX, at);
        let again = self.asm.position();
        match op {
            AtomicOp::Clr => {
                self.copy(wide, RDX, rs);
                self.asm.andn(wide, RDX, RDX, RAX);
            }
            AtomicOp::Eor | AtomicOp::Set => {
                let op = if op == AtomicOp::Eor {
                    Alu::Xor
                } else {
                    Alu::Or
                };
                self.copy(wide, RDX, rs);
                self.asm.alu(wide, op, RDX, RAX);
            }
            _ => {
                let (signed, keep) = match op {
                    AtomicOp::Smax => (true, Cc::G),
                    AtomicOp::Smin => (true, Cc::L),
                    AtomicOp::Umax => (false, Cc::A),
                    _ => (false, Cc::B),
                };
                let other = self.operand(rs, RDX);
                if extends && signed {
                    self.asm.sign_extend(wide, w, RAX, RAX);
                    self.asm.sign_extend(wide, w, RDX, other);
                } else {
                    self.asm.zero_extend(w, RDX, other);
                }
                self.asm.alu(wide, Alu::Cmp, RAX, RDX);
                self.asm.cmov(wide, keep, RDX, RAX);
            }
        }
        // Where another CPU was faster, `rax` is what it stored.
        self.asm.lock_cmpxchg(w, at, RDX);
        let other = self.asm.jump_if(Cc::Ne);
        self.asm.aim(other, again);
    }

    // ------------------------------------------------------------------ operands

    /// `rt` = the lowest `w` bits of `from`, a scratch register, and zeros above.
    fn write_narrow(&mut self, w: Width, rt: Reg, from: Gpr) {
        if rt != Reg::ZR {
            let to = self.dest(rt, from);
            self.asm.zero_extend(w, to, from);
            self.write(rt, to);
        }
    }

    /// `to`, a scratch register, = two registers of 32 bits.
    fn join(&mut self, to: Gpr, low: Reg, high: Reg) {
        let scratch = Mem::state(offset_of!(Cpu, scratch));
        for (half, at) in [(low, 0), (high, 4)] {
            let from = self.read(half, to);
            let at = Mem {
                disp: scratch.disp + at,
                ..scratch
            };
            self.asm.store(Width::B32, at, from);
        }
        self.asm.mov(Width::B64, to, scratch);
    }

    /// Frees `rbx` for `cmpxchg16b`, and gives a register with the address in `rn` that is none of its
    /// operands. The first thing an emitter does.
    fn free_for_16_bytes(&mut self, rn: Reg) -> Gpr {
        if !self.changes_address(rn)
            && let Some(home) = self.home(rn).filter(|&home| home != RBX)
        {
            self.displace(&[RBX]);
            return self.asked_base(rn, home);
        }
        self.displace(&[RBX, RSI]);
        self.asked_base(rn, RSI)
    }

    // ------------------------------------------------------------------ alignment

    /// Faults where an access of 2 to 8 bytes is not inside 16 aligned ones, as ARM does. Uses `rdx`.
    ///
    /// Inside them ARM has it atomic wherever it starts (FEAT_LSE2), and x86 has it so everywhere. Nearly every one is at a
    /// multiple of its size, so what looks further is out of the way: no jump is taken, and no code is fetched that doesn't run.
    fn fault_across_16(&mut self, bytes: u32, at: Gpr) {
        if bytes == 1 {
            return;
        }
        let last = bytes as i32 - 1;
        self.asm.test_imm(Width::B8, at, last);
        let unaligned = self.asm.jump_if(Cc::Ne);
        let back = self.asm.position();
        self.leave(unaligned, Away::Unaligned { at, last, back }, false);
    }

    /// [`Away::Unaligned`].
    pub(crate) fn look_across_16(&mut self, at: Gpr, last: i32, back: u32) {
        self.asm.lea(Width::B64, RDX, Mem::at(at, last));
        self.asm.alu(Width::B64, Alu::Xor, RDX, at);
        self.asm.test_imm(Width::B8, RDX, 16);
        let inside = self.asm.jump_if(Cc::E);
        self.asm.aim(inside, back);
        self.fault_unaligned(at);
        // It never gets here, but no code may end without saying where it goes on.
        let jump = self.asm.jump();
        self.asm.aim(jump, back);
    }

    /// Faults if `at` is no multiple of 16. The runtime then finds out what the ARM instruction accesses.
    fn fault_unaligned(&mut self, at: Gpr) {
        let [scratch, ..] = self.plan.vector_scratch().map(Xmm);
        self.asm.vector_load(scratch, Mem::at(at, 0));
    }
}

/// The second register of a pair that names one.
fn after(first: Reg) -> Reg {
    match first {
        Reg::LR | Reg::ZR => Reg::ZR,
        Reg(number) => Reg(number + 1),
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use state::{Features, Plan};
    use unit::{Ctx, NoPeek, Unit, Words};

    use super::*;
    use crate::{Request, translate};

    const LDXR: u32 = 0xc85f_7c02; // ldxr x2, [x0]
    const STXR: u32 = 0xc803_7c02; // stxr w3, x2, [x0]
    const LDR: u32 = 0xf940_0044; // ldr x4, [x2]
    const STR: u32 = 0xf900_0023; // str x3, [x1]
    const LDADD: u32 = 0xf823_0024; // ldadd x3, x4, [x1]
    const RET: u32 = 0xd65f_03c0;

    /// How often the unit notes that something came between, before its first store-exclusive and in all.
    fn notes(words: &[u32]) -> [usize; 2] {
        let mut unit = Unit::default();
        let request = Request {
            words,
            entry: 0,
            ctx: Ctx::default(),
            tagged: &[],
            ends: &Words::NONE,
            splits: &Words::NONE,
            ways: None,
            plan: &Plan::new(Features::default()),
            limit: words.len() as u32,
        };
        translate(&request, &mut NoPeek, &mut unit);
        assert_eq!(unit.check(), Ok(()));
        let buffers = &mut crate::asm::Buffers::default();
        let mut asm = Asm::new([0, 1, 2], Vec::new(), buffers);
        let byte = Mem::state(offset_of!(Cpu, excl_addr) + Cpu::BETWEEN_AT);
        asm.store_imm(Width::B8, byte, i32::from(Cpu::BETWEEN));
        let note = &asm.finish(buffers)[..];
        let places: Vec<usize> = unit
            .code
            .windows(note.len())
            .enumerate()
            .filter(|(_, code)| *code == note)
            .map(|(at, _)| at)
            .collect();
        let store = words.iter().position(|&word| word == STXR);
        let row = unit
            .side
            .iter()
            .find(|row| Some(row.word as usize) == store);
        let before = |&&at: &&usize| row.is_some_and(|row| at < row.host as usize);
        [places.iter().filter(before).count(), places.len()]
    }

    #[test]
    fn only_a_pair_with_something_between_says_so() {
        const CMP: u32 = 0xeb01_005f; // cmp x2, x1
        const OUT: u32 = 0x5400_0801; // b.ne +64
        assert_eq!(notes(&[LDXR, CMP, STXR, LDR, RET]), [0; 2]);
        assert_eq!(notes(&[LDXR, LDADD, STXR, RET]), [1; 2]);
        assert_eq!(notes(&[LDXR, STR, STXR, RET]), [0; 2]);
        // On the way out alone.
        assert_eq!(notes(&[LDXR, CMP, OUT, STXR, RET]), [0, 1]);
        // At the end of the words.
        assert_eq!(notes(&[LDXR, CMP]), [0, 1]);
        assert_eq!(notes(&[LDXR]), [0, 1]);
    }

    type Pairs = &'static [(&'static str, &'static [u32])];

    /// Nothing is left as they store of what was loaded between the two by way of the first one's value.
    #[rustfmt::skip]
    const BY_VALUE: Pairs = &[
        ("one up, unless a flag behind a pointer in the word says no", &[
            0xc85f_7c10, // 2: ldxr x16,[x0]
            0x927d_b202, // and x2,x16,#0xfffffffffff8
            0xf940_1051, // ldr x17,[x2,#32]
            0x3610_0131, // tbz w17,#2,8f
            0x3600_0110, // tbz w16,#0,8f
            0xd378_fe11, // lsr x17,x16,#56
            0xf103_fe3f, // cmp x17,#255
            0x5400_00a0, // b.eq 8f
            0x8b03_0211, // add x17,x16,x3
            0xc810_7c11, // stxr w16,x17,[x0]
            0x35ff_fed0, // cbnz w16,2b
            0xd65f_03c0, // ret
            0xd503_3f5f, // 8: clrex
            0xd65f_03c0, // ret
        ]),
        ("one down, or another value where the count is 0", &[
            0xc85f_7c10, // 2: ldxr x16,[x0]
            0x927d_b211, // and x17,x16,#0xfffffffffff8
            0xf940_1231, // ldr x17,[x17,#32]
            0x3610_0191, // tbz w17,#2,8f
            0x3600_0170, // tbz w16,#0,8f
            0xd378_fe11, // lsr x17,x16,#56
            0xb400_00b1, // cbz x17,7f
            0xcb03_0211, // sub x17,x16,x3
            0xc810_fc11, // stlxr w16,x17,[x0]
            0x35ff_fef0, // cbnz w16,2b
            0xd65f_03c0, // ret
            0xaa04_03f1, // 7: mov x17,x4
            0xc810_fc11, // stlxr w16,x17,[x0]
            0x35ff_fe70, // cbnz w16,2b
            0xd65f_03c0, // ret
            0xd503_3f5f, // 8: clrex
            0xd65f_03c0, // ret
        ]),
        ("a register that had what was loaded, and has something else by then", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xaa03_03e4, // mov x4,x3
            0xc806_7c04, // stxr w6,x4,[x0]
            0xd65f_03c0, // ret
        ]),
        ("loads in a loop, for nothing", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xaa02_03e5, // mov x5,x2
            0xf863_7824, // 1: ldr x4,[x1,x3,lsl #3]
            0xf100_0463, // subs x3,x3,#1
            0x54ff_ffc1, // b.ne 1b
            0xaa05_03e4, // mov x4,x5
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("a branch on it back to the load-exclusive", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xb4ff_ffc4, // cbz x4,_new
            0x9100_0444, // add x4,x2,#1
            0xc806_7c04, // stxr w6,x4,[x0]
            0xd65f_03c0, // ret
        ]),
        ("an address that moves on with the load, and has nothing to do with the word", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf840_8424, // ldr x4,[x1],#8
            0xaa03_03e4, // mov x4,x3
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("a store", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf900_0023, // str x3,[x1]
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("a flag of a class at a fixed address, which goes into the word", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_1024, // ldr x4,[x1,#32]
            0xf940_0084, // ldr x4,[x4]
            0xb37f_0082, // bfi x2,x4,#1,#1
            0xc806_7c02, // stxr w6,x2,[x0]
            0xd65f_03c0, // ret
        ]),
    ];

    /// Something is, or it can't be told, or something else than a load or a plain store comes between.
    #[rustfmt::skip]
    const STRICT: Pairs = &[
        ("a number taken out of a ring, for behind the store", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf862_7824, // ldr x4,[x1,x2,lsl #3]
            0x9100_0445, // add x5,x2,#1
            0xc806_7c05, // stxr w6,x5,[x0]
            0xaa04_03e0, // mov x0,x4
            0xd65f_03c0, // ret
        ]),
        ("flags, for behind the store", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xf100_009f, // cmp x4,#0
            0xaa03_03e4, // mov x4,x3
            0xc806_7c05, // stxr w6,x5,[x0]
            0x9a9f_17e0, // cset x0,eq
            0xd65f_03c0, // ret
        ]),
        ("a vector register that has it", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0x3dc0_0044, // ldr q4,[x2]
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("a register that has it, though nobody reads it", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xc806_7c05, // stxr w6,x5,[x0]
            0xaa03_03e4, // mov x4,x3
            0xd65f_03c0, // ret
        ]),
        ("a register that has a part of it", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xf280_0024, // movk x4,#1
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("a value picked by flags", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xf100_009f, // cmp x4,#0
            0x9a83_0045, // csel x5,x2,x3,eq
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("one more, by flags", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xf100_009f, // cmp x4,#0
            0x9a82_0445, // csinc x5,x2,x2,eq
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("a carry", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xab03_0084, // adds x4,x4,x3
            0x9a1f_0045, // adc x5,x2,xzr
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("the address", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0x8b04_0005, // add x5,x0,x4
            0xc806_7ca3, // stxr w6,x3,[x5]
            0xd65f_03c0, // ret
        ]),
        ("by a vector register", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xfd40_0044, // ldr d4,[x2]
            0x9e66_0085, // fmov x5,d4
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("into a part of one", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0x9e67_0041, // fmov d1,x2
            0x0d40_9021, // ld1 {v1.s}[1],[x1]
            0x9e66_0025, // fmov x5,d1
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("stored and loaded again", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xf900_03e4, // str x4,[sp]
            0xf940_03e5, // ldr x5,[sp]
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("a call", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0x9400_0001, // bl 1f
            0xc806_7c05, // 1: stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("two stores, one for each way of a branch on it", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xb400_0064, // cbz x4,1f
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
            0xc806_7c03, // 1: stxr w6,x3,[x0]
            0xd65f_03c0, // ret
        ]),
        ("two values, one for each way", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xaa03_03e5, // mov x5,x3
            0xb400_0044, // cbz x4,1f
            0xaa02_03e5, // mov x5,x2
            0xc806_7c05, // 1: stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
        ("a value that the next round of a loop stores", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xaa02_03e5, // mov x5,x2
            0xaa05_03e7, // 1: mov x7,x5
            0xf940_0045, // ldr x5,[x2]
            0xf100_0463, // subs x3,x3,#1
            0x54ff_ffa1, // b.ne 1b
            0xc806_7c07, // stxr w6,x7,[x0]
            0xd65f_03c0, // ret
        ]),
        ("by FPCR", &[
            0xc85f_7c02, // ldxr x2,[x0]
            0xf940_0044, // ldr x4,[x2]
            0xd51b_4404, // msr fpcr,x4
            0xd53b_4405, // mrs x5,fpcr
            0xc806_7c05, // stxr w6,x5,[x0]
            0xd65f_03c0, // ret
        ]),
    ];

    #[test]
    fn a_pair_goes_by_its_value_unless_something_is_left_of_a_load_in_between() {
        for (what, words) in BY_VALUE {
            assert_eq!(notes(words)[1], 0, "{what}");
        }
        for (what, words) in STRICT {
            assert_eq!(notes(words)[1], 1, "{what}");
        }
    }

    #[test]
    fn a_way_out_behind_a_load_in_between_says_so() {
        // The branch on what was loaded leaves the unit, and the store behind it goes by the value.
        const AWAY: u32 = 0xb400_0804; // cbz x4, +64
        const MOV: u32 = 0xaa03_03e4; // mov x4, x3
        assert_eq!(notes(&[LDXR, LDR, AWAY, MOV, STXR, RET]), [0, 1]);
        assert_eq!(notes(&[LDXR, LDR]), [0, 1]);
    }
}
