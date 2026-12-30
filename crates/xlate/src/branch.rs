//! Branches, calls, returns, exceptions, hints and barriers, and the system registers programs use most.
//!
//! **Calls** push the ARM return address and then call, so the pair on the return stack is that address
//! and the host's. **A return** compares the ARM address it goes to with the one in the pair: if they
//! are the same, the host's `ret` goes to the right place, and the CPU has predicted it.

use core::mem::offset_of;

use a64::{Auth, BarrierOp, BranchOp, ExcOp, HintOp, Inst, Reg, SysOp, SysReg};
use el1::psci;
use state::{Cpu, Private, Shown, Vcpu};
use unit::{Ctx, Stub};

use crate::asm::{Alu, Asm, Cc, Mem, Near, RAX, RCX, RDX, RSP, Rm, Shift, Width, Xmm};
use crate::emit::{Away, Done, Emitter, Test, Uncovered};
use crate::region::is_call;
use crate::system::DC_ZVA;
use crate::vop::{VMOVD, VPOR, VPTEST};

/// One of the places that together are FPSR.QC.
fn qc(n: usize) -> Mem {
    Mem::state(offset_of!(Cpu, qc) + 16 * n)
}

/// The register that an instruction signs or authenticates a pointer with. As that gives the pointer itself, nobody reads the
/// register, and a MOVK in front of it counts on that: signing in earnest takes the instruction out of this list.
pub(crate) fn unread_modifier(inst: &Inst) -> Option<Reg> {
    match *inst {
        Inst::Pac { modifier, .. }
        | Inst::BranchReg {
            auth: Auth::With { modifier, .. },
            ..
        } => Some(modifier),
        _ => None,
    }
}

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn branch(&mut self, inst: &Inst) -> Done {
        match *inst {
            Inst::B { off } => {
                let to = self.target(off);
                self.go_if(Test::Always, to);
            }
            Inst::Bl { off } => {
                let to = self.target(off);
                let call = self.call(Asm::exit_call);
                self.exit_from(call, to);
                self.come_back();
            }
            Inst::BCond { cond, off, .. } => {
                let test = self.test(cond);
                let to = self.target(off);
                self.go_if(test, to);
            }
            Inst::Cbz { sf, nz, rt, off } => {
                let w = if sf { Width::B64 } else { Width::B32 };
                match self.operand(rt, RAX) {
                    Rm::Reg(t) => self.asm.test(w, t, t),
                    slot @ Rm::Mem(_) => self.asm.alu_imm(w, Alu::Cmp, slot, 0),
                }
                let to = self.target(off);
                self.go_if(Test::One(if nz { Cc::Ne } else { Cc::E }), to);
            }
            Inst::Tbz { nz, rt, bit, off } => {
                let t = self.operand(rt, RAX);
                // Bits 32 to 63 have no constant of 32 bits; a byte register does for the lowest 7.
                let set = if bit < 7 {
                    self.asm.test_imm(Width::B8, t, 1 << bit);
                    Cc::Ne
                } else if bit < 32 {
                    self.asm.test_imm(Width::B32, t, 1 << bit);
                    Cc::Ne
                } else {
                    self.asm.bit(Width::B64, t, bit);
                    Cc::B
                };
                let to = self.target(off);
                self.go_if(Test::One(if nz { set } else { set.not() }), to);
            }
            // Checking a signed pointer gives the pointer: section 5 of docs/interfaces.md.
            Inst::BranchReg {
                op,
                rn,
                auth: Auth::No | Auth::With { .. },
            } => match op {
                BranchOp::Br => self.branch_to(rn),
                BranchOp::Blr => {
                    self.copy(Width::B64, RAX, rn);
                    if self.has_sites() {
                        let call = self.call(Asm::exit_call);
                        self.leave(call, Away::Site, true);
                    } else {
                        let call = self.call(Asm::call);
                        self.looks_up(call);
                    }
                    self.come_back();
                }
                BranchOp::Ret => {
                    let to = self.read(rn, RAX);
                    self.asm.alu(Width::B64, Alu::Cmp, to, Mem::at(RSP, 8));
                    let other = self.asm.jump_if(Cc::Ne);
                    self.asm.ret();
                    self.leave(other, Away::Address(to), false);
                }
            },
            Inst::Exc {
                op: ExcOp::Svc,
                imm,
            } => {
                self.guest_address(RAX, i64::from(self.word()) * 4 + 4);
                self.asm.mov_imm(RDX, imm.into());
                self.stub(Stub::Svc);
            }
            Inst::Exc { .. } if is_call(inst, self.ctx) => self.call_firmware(),
            Inst::Exc { op, .. } => self.stub(match op {
                ExcOp::Hvc => Stub::Hvc,
                ExcOp::Brk => Stub::Brk,
                _ => return Err(Uncovered),
            }),
            Inst::Eret { .. } => self.stub(Stub::Eret),
            Inst::Hint { op, .. } => match op {
                HintOp::Yield => self.stub(Stub::Yield),
                HintOp::Wfe => self.stub(Stub::Wfe),
                HintOp::Wfi => self.stub(Stub::Wfi),
                HintOp::Sev | HintOp::Sevl => self.stub(Stub::Sev),
                // The others may be taken for NOP, those without a name included.
                _ => {}
            },
            // Signing a pointer gives the pointer too. What it is signed with is [`unread_modifier`].
            Inst::Pac { .. } => {}
            Inst::Barrier { op, option } => match op {
                // x86 keeps the order of loads, and of stores: only a store before a load needs help.
                BarrierOp::Dmb if matches!(option & 3, 1 | 2) => {}
                BarrierOp::Dmb => self.asm.barrier(),
                BarrierOp::Dsb | BarrierOp::DsbNxs if self.ctx.has(Ctx::EL1) => {
                    self.finish_or_go_on()
                }
                BarrierOp::Dsb | BarrierOp::DsbNxs => self.stub(Stub::DsbIsh),
                // Nothing is left to do: a write of a register that changes how code runs leaves the unit,
                // and so does a DSB that has waited for dropped code, on every vCPU that may be in it. Only
                // a reading of the counter before it is to come before a load behind it.
                BarrierOp::Isb => self.order_the_counter(),
                // No load behind it may run ahead of it, by which another program could tell what was loaded.
                BarrierOp::Sb => self.asm.wait_for_all(),
                BarrierOp::Clrex => {
                    let address = Mem::state(offset_of!(Cpu, excl_addr));
                    self.asm.store_imm(Width::B64, address, -1);
                }
            },
            Inst::Mrs { rt, reg } => return self.read_system(rt, reg),
            Inst::Msr { reg, rt } => return self.write_system(reg, rt),
            Inst::Sys { op, rt } => {
                let stub = maintenance(op).ok_or(Uncovered)?;
                self.copy(Width::B64, RAX, rt);
                self.stub(stub);
            }
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    /// `DSB` at EL1, where nearly all have only the order of memory to see to: a TLBI or an IC that waits for
    /// one, from whichever level, is the host's.
    fn finish_or_go_on(&mut self) {
        self.asm.barrier();
        let unfinished = offset_of!(Vcpu, private) + offset_of!(Private, unfinished);
        self.asm.mov(Width::B64, RCX, Mem::state(unfinished));
        let none = self.asm.skip_if_rcx_zero();
        let jump = self.asm.jump();
        self.leave(jump, Away::For(Stub::DsbIsh), false);
        self.asm.land(none);
    }

    /// `HVC #0` at EL1. Setting keys of signatures is all that a kernel calls often, at each switch between
    /// programs, and nothing here has any. The host does the other functions.
    fn call_firmware(&mut self) {
        // The comparison overwrites EFLAGS, and every flag outlives the call.
        if !self.have_saved() {
            return;
        }
        let (first, last) = psci::OFTEN.into_inner();
        self.copy(Width::B32, RAX, Reg(0));
        self.asm
            .alu_imm(Width::B32, Alu::Sub, RAX, first.cast_signed());
        self.asm
            .alu_imm(Width::B32, Alu::Cmp, RAX, (last - first).cast_signed());
        let other = self.asm.jump_if(Cc::A);
        self.leave(other, Away::For(Stub::Hvc), false);
        // As the way through the hypervisor would have it, like an ISB.
        self.order_the_counter();
        let to = self.dest(Reg(0), RAX);
        self.asm.mov_imm(to, 0);
        self.write(Reg(0), to);
    }

    /// The word that a branch by `off` bytes goes to.
    fn target(&self, off: i32) -> i64 {
        i64::from(self.word()) + i64::from(off / 4)
    }

    /// A call, whose target is still to be said, and [`Emitter::come_back`] after it.
    fn call(&mut self, call: impl FnOnce(&mut Asm) -> Near) -> Near {
        let link = self.dest(Reg::LR, RDX);
        self.guest_address(link, (i64::from(self.word()) + 1) * 4);
        self.write(Reg::LR, link);
        // Where the stack is full, this alone is done again (docs/interfaces.md, section 9, rule 5).
        self.asm.push(link);
        call(&mut self.asm)
    }

    fn read_system(&mut self, rt: Reg, register: SysReg) -> Done {
        let field = match register {
            SysReg::NZCV => {
                if !self.have_saved() {
                    return Ok(());
                }
                self.asm
                    .mov(Width::B32, RCX, Mem::state(offset_of!(Cpu, flags)));
                self.saved_to_arm();
                self.write(rt, RAX);
                return Ok(());
            }
            SysReg::FPCR => {
                let to = self.dest(rt, RAX);
                self.asm
                    .mov(Width::B32, to, Mem::state(offset_of!(Cpu, fpcr)));
                self.write(rt, to);
                return Ok(());
            }
            SysReg::FPSR => {
                self.float_status();
                self.write(rt, RAX);
                return Ok(());
            }
            SysReg::TPIDR_EL0 => offset_of!(Cpu, tpidr_el0),
            SysReg::TPIDRRO_EL0 => offset_of!(Vcpu, shown) + offset_of!(Shown, tpidrro_el0),
            _ => {
                self.stub_for(register, Stub::SysRead);
                self.write(rt, RAX);
                return Ok(());
            }
        };
        let to = self.dest(rt, RAX);
        self.asm.mov(Width::B64, to, Mem::state(field));
        self.write(rt, to);
        Ok(())
    }

    /// `other`, but for registers that a host does at once.
    fn stub_for(&mut self, register: SysReg, other: Stub) {
        let stub = if el1::is_quick(register) {
            self.quick_or(register, other)
        } else {
            other
        };
        self.stub(stub);
    }

    /// [`Stub::Quick`] with what it has to know, but for programs, which have `other`.
    pub(crate) fn quick_or(&mut self, register: SysReg, other: Stub) -> Stub {
        if !self.ctx.has(Ctx::EL1) {
            return other;
        }
        self.asm.mov_imm(RCX, register.0.into());
        Stub::Quick
    }

    fn write_system(&mut self, register: SysReg, rt: Reg) -> Done {
        match register {
            SysReg::NZCV => {
                self.copy(Width::B32, RCX, rt);
                self.arm_to_saved();
                self.asm
                    .store(Width::B32, Mem::state(offset_of!(Cpu, flags)), RAX);
                self.flags_are_saved();
            }
            SysReg::TPIDR_EL0 => {
                let from = self.read(rt, RAX);
                self.asm
                    .store(Width::B64, Mem::state(offset_of!(Cpu, tpidr_el0)), from);
            }
            SysReg::FPSR => self.set_float_status(rt),
            // Other modes are another unit's. Most writes put back what is there.
            SysReg::FPCR => {
                self.copy(Width::B64, RAX, rt);
                self.asm.mov(Width::B32, RCX, RAX);
                self.asm
                    .alu_imm(Width::B32, Alu::And, RCX, Cpu::FPCR_BITS as i32);
                let now = Mem::state(offset_of!(Cpu, fpcr));
                self.asm.alu(Width::B32, Alu::Cmp, RCX, now);
                let changes = self.asm.jump_if(Cc::Ne);
                self.leave(changes, Away::Through(Stub::SysWrite, 0), false);
            }
            _ => {
                self.copy(Width::B64, RAX, rt);
                self.stub_for(register, Stub::SysWrite);
            }
        }
        Ok(())
    }

    /// `rax` = FPSR, as [`Cpu::fpsr`] and the runtime have it: what MXCSR has noted since it was last cleared
    /// belongs to it.
    fn float_status(&mut self) {
        let noted = Mem::state(offset_of!(Cpu, scratch));
        self.asm.store_mxcsr(noted);
        self.asm.mov(Width::B32, RAX, noted);
        // One that is not masked did not happen to an instruction that was done.
        self.asm.mov(Width::B32, RCX, RAX);
        self.asm.shift(Width::B32, Shift::Shr, RCX, 7);
        self.asm.alu(Width::B32, Alu::And, RAX, RCX);
        // Invalid is bit 0 in both. The others are one lower, but for x86's own at bit 1.
        self.asm.mov(Width::B32, RCX, RAX);
        self.asm.alu_imm(Width::B32, Alu::And, RCX, 1);
        self.asm.shift(Width::B32, Shift::Shr, RAX, 1);
        self.asm.alu_imm(Width::B32, Alu::And, RAX, 0x1e);
        self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
        let sum = Mem::state(offset_of!(Cpu, fpsr));
        if self.ctx.has(Ctx::FP_AS_X86) {
            // A denormal operand that was taken for what it is. Only here ARM tells of that too.
            self.asm.mov(Width::B32, RCX, noted);
            self.asm.alu_imm(Width::B32, Alu::And, RCX, 1 << 1);
            self.asm.shift(Width::B32, Shift::Shl, RCX, 6);
            self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
        }
        self.asm.alu(Width::B32, Alu::Or, RAX, sum);
        let [any, ..] = self.vector_scratch();
        self.asm.vector_load(any, qc(0));
        for n in 1..Cpu::QCS {
            self.asm.vector(VPOR, any, any, qc(n));
        }
        self.asm.mov_imm(RCX, 0);
        self.asm.vector_flags(VPTEST, any, any);
        self.asm.set(Cc::Ne, RCX);
        self.asm
            .shift(Width::B32, Shift::Shl, RCX, Cpu::QC.trailing_zeros() as u8);
        self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
    }

    /// The same for a write.
    fn set_float_status(&mut self, rt: Reg) {
        const NOTED: i32 = 0x3f;
        /// MXCSR's modes for denormal numbers.
        const MODES: i32 = 1 << 15 | 1 << 6;
        let bits = (Cpu::FPSR_BITS & !Cpu::QC) as i32;
        self.copy(Width::B32, RAX, rt);
        if self.ctx.has(Ctx::FP_FLUSH) {
            // They are on because FPSR has told of such numbers. The runtime sees whether it still does.
            let now = Mem::state(offset_of!(Cpu, scratch));
            self.asm.store_mxcsr(now);
            self.asm.test_imm(Width::B32, now, MODES);
            let is_on = self.asm.jump_if(Cc::Ne);
            self.leave(is_on, Away::Through(Stub::SysWrite, 0), false);
        }
        self.asm.mov(Width::B32, RCX, RAX);
        self.asm.alu_imm(Width::B32, Alu::And, RAX, bits);
        self.asm.alu_imm(Width::B32, Alu::And, RCX, Cpu::QC as i32);
        self.asm
            .store(Width::B32, Mem::state(offset_of!(Cpu, fpsr)), RAX);
        let [none, ..] = self.vector_scratch();
        self.vector_set(none, 0);
        for n in 1..Cpu::QCS {
            self.asm.vector_store_all(qc(n), none);
        }
        self.asm.vector_from(VMOVD, Width::B32, none, Xmm(0), RCX);
        self.asm.vector_store_all(qc(0), none);
        let noted = Mem::state(offset_of!(Cpu, scratch));
        self.asm.store_mxcsr(noted);
        self.asm.test_imm(Width::B32, noted, NOTED);
        // To load it takes longer than all of the rest.
        let none = self.asm.skip_if(Cc::E);
        self.asm.alu_imm(Width::B32, Alu::And, noted, !NOTED);
        self.asm.load_mxcsr(noted);
        self.asm.land(none);
    }

    /// `eax` = NZCV as ARM has it, from the saved form in `ecx`: N and Z are in bits 15 and 14, the
    /// inverse of C in bit 8, V in bit 0. Of Intel's flags PF is in bit 10, and goes along with N and Z, and AF in bit 12.
    fn saved_to_arm(&mut self) {
        use Shift::Shl;
        self.asm.mov(Width::B32, RAX, RCX);
        let highest = if self.has_intels_flags() {
            0xc400
        } else {
            0xc000
        };
        self.asm.alu_imm(Width::B32, Alu::And, RAX, highest);
        self.asm.shift(Width::B32, Shl, RAX, 16);
        if self.has_intels_flags() {
            self.asm.mov(Width::B32, RDX, RCX);
            self.asm.alu_imm(Width::B32, Alu::And, RDX, 1 << 12);
            self.asm.shift(Width::B32, Shl, RDX, 15);
            self.asm.alu(Width::B32, Alu::Or, RAX, RDX);
        }
        self.asm.mov(Width::B32, RDX, RCX);
        self.asm.not(Width::B32, RDX);
        self.asm.alu_imm(Width::B32, Alu::And, RDX, 1 << 8);
        self.asm.shift(Width::B32, Shl, RDX, 21);
        self.asm.alu(Width::B32, Alu::Or, RAX, RDX);
        self.asm.alu_imm(Width::B32, Alu::And, RCX, 1);
        self.asm.shift(Width::B32, Shl, RCX, 28);
        self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
    }

    /// The other way.
    fn arm_to_saved(&mut self) {
        use Shift::Shr;
        self.asm.mov(Width::B32, RAX, RCX);
        self.asm.shift(Width::B32, Shr, RAX, 16);
        let highest = if self.has_intels_flags() {
            0xc400
        } else {
            0xc000
        };
        self.asm.alu_imm(Width::B32, Alu::And, RAX, highest);
        if self.has_intels_flags() {
            self.asm.mov(Width::B32, RDX, RCX);
            self.asm.shift(Width::B32, Shr, RDX, 15);
            self.asm.alu_imm(Width::B32, Alu::And, RDX, 1 << 12);
            self.asm.alu(Width::B32, Alu::Or, RAX, RDX);
        }
        self.asm.mov(Width::B32, RDX, RCX);
        self.asm.not(Width::B32, RDX);
        self.asm.shift(Width::B32, Shr, RDX, 21);
        self.asm.alu_imm(Width::B32, Alu::And, RDX, 1 << 8);
        self.asm.alu(Width::B32, Alu::Or, RAX, RDX);
        self.asm.shift(Width::B32, Shr, RCX, 28);
        self.asm.alu_imm(Width::B32, Alu::And, RCX, 1);
        self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
    }
}

/// Who does it, for the instructions for caches, address translation and TLBs. `None` for DC ZVA, which
/// is a store, and for what has no name.
fn maintenance(op: SysOp) -> Option<Stub> {
    op.name()?;
    match (op.crn(), op.crm()) {
        _ if op == DC_ZVA => None,
        (7, 1 | 5) => Some(Stub::Ic),
        (7, 8 | 9) => Some(Stub::At),
        (7, 4 | 6 | 10..=14) => Some(Stub::Dc),
        (8 | 9, _) => Some(Stub::Tlbi),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use state::{Features, Plan};
    use unit::{Ctx, NoPeek, Reloc, Unit};

    use super::*;
    use crate::{Request, translate};

    fn unit(ctx: Ctx, words: &[u32]) -> Unit {
        let mut unit = Unit::default();
        let request = Request {
            words,
            entry: 0,
            ctx,
            tagged: &[],
            ends: &unit::Words::NONE,
            splits: &unit::Words::NONE,
            ways: None,
            plan: &Plan::new(Features::default()),
            limit: words.len() as u32,
        };
        translate(&request, &mut NoPeek, &mut unit);
        unit
    }

    #[test]
    fn nothing_runs_ahead_of_a_barrier_against_speculation() {
        const LFENCE: [u8; 3] = [0x0f, 0xae, 0xe8];
        // b.hs +8; sb; ldr x0, [x1]
        let words = [0x5400_0042, 0xd503_30ff, 0xf940_0020];
        for ctx in [Ctx::default(), Ctx::default().with(Ctx::EL1)] {
            let unit = unit(ctx, &words);
            assert!(unit.code.windows(3).any(|bytes| bytes == LFENCE), "{ctx:?}");
        }
    }

    #[test]
    fn a_branch_out_goes_straight_to_the_other_unit() {
        // CBZ X0, TBZ W1 #3, BL and B, each 256 bytes ahead.
        let unit = unit(
            Ctx::default(),
            &[0xb400_0800, 0x3618_0801, 0x9400_0040, 0x1400_0040],
        );
        assert_eq!(unit.check(), Ok(()));
        let exits: Vec<_> = unit
            .exits
            .iter()
            .map(|exit| (unit.code[exit.host as usize], exit.target))
            .collect();
        let equal = 0x80 | Cc::E as u8;
        let there = [
            (equal, 256),
            (equal, 260),
            (unit::CALL, 264),
            (unit::JMP, 268),
        ];
        assert_eq!(exits, there);
        let last = unit.exits[3].host as usize;
        assert_eq!(unit.code.len(), last + 5, "nothing is off the way");
    }

    #[test]
    fn a_call_through_a_register_looks_its_target_up_by_the_code_that_all_units_share() {
        let unit = unit(Ctx::default(), &[0xd63f_0100]); // blr x8
        let looks_up =
            |reloc: &&Reloc| matches!(reloc, Reloc::Stub { id, .. } if *id == Stub::Lookup);
        assert_eq!(unit.relocs.iter().filter(looks_up).count(), 1);
        // The address, X30, the pair and the call, and the way out behind them.
        assert!(unit.code.len() < 48, "{:x?}", unit.code);
    }

    /// A table of distances from itself behind the words of a program.
    struct Table<'a>(&'a [u8]);

    impl unit::Peek for Table<'_> {
        fn read(&mut self, _: i64, into: &mut [u8]) -> bool {
            let count = into.len().min(self.0.len());
            into[..count].copy_from_slice(&self.0[..count]);
            true
        }

        fn pointer(&mut self, _: i64) -> Option<i64> {
            None
        }
    }

    #[test]
    fn the_cases_of_a_loop_jump_back_from_all_quarters_of_16_bytes() {
        const CASES: i32 = 8;
        // adr x9, to the table; ldrsw x16, [x9, x0, lsl #2]; add x16, x16, x9; br x16
        let mut words = alloc::vec![
            0x1000_0009 | (4 + 2 * CASES as u32) << 5,
            0xb8a0_7930,
            0x8b09_0210,
            0xd61f_0200,
        ];
        for case in 0..CASES {
            let back = -(words.len() as i32 + 1);
            // add x1, x1, #case; b, to the start
            words.extend([
                0x9100_0421 + (case << 10) as u32,
                0x1400_0000 | back as u32 & 0x03ff_ffff,
            ]);
        }
        let entries = (0..CASES).map(|case| 8 * (case - CASES));
        let entries: Vec<u8> = entries
            .chain([1 << 20])
            .flat_map(i32::to_le_bytes)
            .collect();
        for ways in [None, Some([&unit::Words::NONE; 2])] {
            let mut unit = Unit::default();
            let request = Request {
                words: &words,
                entry: 0,
                ctx: Ctx::default(),
                tagged: &[],
                ends: &unit::Words::NONE,
                splits: &unit::Words::NONE,
                ways,
                plan: &Plan::new(Features::default()),
                limit: words.len() as u32,
            };
            translate(&request, &mut Table(&entries), &mut unit);
            assert_eq!(unit.check(), Ok(()));
            let mut jumps = [0; 4];
            for rows in unit.side.windows(2) {
                if (5..words.len())
                    .step_by(2)
                    .any(|word| word == rows[0].word as usize)
                {
                    jumps[(rows[1].host as usize - 1) / 4 % 4] += 1;
                }
            }
            // A turn is there twice.
            assert_eq!(jumps, [CASES / 2; 4]);
        }
    }

    /// Memory in which each pointer leads 1 MiB ahead, or is not there yet.
    struct Ahead(Option<i64>);

    impl unit::Peek for Ahead {
        fn read(&mut self, _: i64, _: &mut [u8]) -> bool {
            false
        }

        fn pointer(&mut self, _: i64) -> Option<i64> {
            self.0
        }
    }

    #[test]
    fn a_jump_through_a_pointer_goes_straight_to_where_it_led_only_if_the_code_names_its_place() {
        const ADRP: u32 = 0xb000_0010; // adrp x16, the next page
        const LDR: u32 = 0xf940_0610; // ldr x16, [x16, #8]
        const BR: u32 = 0xd61f_0200; // br x16
        const NOP: u32 = 0xd503_201f;
        // As a message of Objective-C is sent: adrp x1; ldr x1, [x1, #8]; adrp x17; add x17, x17, #16; ldr x16, [x17]; braa x16, x17
        let message = [
            0xb000_0001,
            0xf940_0421,
            0xb000_0011,
            0x9100_4231,
            0xf940_0230,
            0xd71f_0a11,
        ];
        // cbz x0, to the load
        let around = [0xb400_0040, ADRP, LDR, BR];
        for (words, exits) in [
            (&[ADRP, LDR, BR][..], 1),
            (&[ADRP, NOP, LDR, BR], 1),
            (&message, 1),
            // Somebody else may come to the load, the place may be behind a call, or the pointer changed.
            (&around, 0),
            (&[ADRP, 0x9400_0040, LDR, BR], 0),
            (&[ADRP, LDR, NOP, BR], 0),
            (&[ADRP, LDR, 0xd61f_0220], 0), // br x17
            (&[NOP, LDR, BR], 0),
        ] {
            let branch = [words.len() as u16 - 1];
            // Over 2 GiB is as good as near, and over 8 GiB no branch out of a unit goes.
            for (there, tagged) in [
                (Some(1 << 20), &[][..]),
                (Some(1 << 20), &branch),
                (Some(5 << 29), &[]),
                (Some(-5 << 29), &branch),
                (Some(1 << 33), &[]),
                (Some(unit::AWAY), &[]),
                (None, &[]),
                (None, &branch),
            ] {
                let goes = there.is_none_or(|by| i32::try_from(by / 4).is_ok());
                let exits = if goes { exits } else { 0 };
                let mut unit = Unit::default();
                let request = Request {
                    words,
                    entry: 0,
                    ctx: Ctx::default(),
                    tagged,
                    ends: &unit::Words::NONE,
                    splits: &unit::Words::NONE,
                    ways: None,
                    plan: &Plan::new(Features::default()),
                    limit: words.len() as u32,
                };
                translate(&request, &mut Ahead(there), &mut unit);
                assert_eq!(unit.check(), Ok(()));
                let known = unit.exits.iter().filter(|exit| Some(exit.target) == there);
                let expected = if there.is_some() { exits } else { 0 };
                assert_eq!(known.count(), expected, "{words:x?}, {there:?}");
                let has = |stub: Stub| {
                    let is_it =
                        |reloc: &Reloc| matches!(reloc, Reloc::Stub { id, .. } if *id == stub);
                    unit.relocs.iter().any(is_it)
                };
                assert!(has(Stub::Lookup), "the way for another pointer");
                // It asks for a unit that knows the pointer of then, but once only.
                assert_eq!(
                    has(Stub::Moved),
                    exits == 1 && tagged.is_empty(),
                    "{words:x?}, {there:?}"
                );
            }
        }
    }

    /// With each way that the code before it is long.
    #[test]
    fn a_branch_to_an_address_in_a_register_has_a_place_for_guesses_at_el1() {
        const BLR: u32 = 0xd63f_0120; // blr x9
        const BR: u32 = 0xd61f_0120; // br x9
        const ADD: u32 = 0x9100_0421; // add x1, x1, #1
        for (words, opcode) in [
            (&[BLR][..], unit::CALL),
            (&[ADD, BLR], unit::CALL),
            (&[BR], unit::JMP),
            (&[ADD, BR], unit::JMP),
            (&[ADD, ADD, ADD, BR], unit::JMP),
        ] {
            let unit = unit(Ctx::EL1, words);
            assert_eq!(unit.check(), Ok(()));
            let sites = unit.relocs.iter().filter_map(|reloc| match *reloc {
                Reloc::Site { at } => Some(at as usize),
                _ => None,
            });
            let sites: Vec<_> = sites.collect();
            let [at] = sites[..] else {
                panic!("{words:x?} has places {sites:?}");
            };
            assert_eq!((unit.code[at - 1], at % 4), (opcode, 0));
            // To `mov` or `lea` of the lookup, which is in the unit.
            let distance = unit.code[at..].first_chunk().unwrap();
            let to = at + 4 + u32::from_le_bytes(*distance) as usize;
            let looks = unit.relocs.iter().find_map(|reloc| match *reloc {
                Reloc::Stub {
                    at,
                    id: Stub::Lookup,
                } => Some(at as usize),
                _ => None,
            });
            assert!(looks.is_some_and(|looks| (to..to + 60).contains(&looks)));
        }
        let user = unit(Ctx::default(), &[BLR]);
        let is_site = |reloc: &Reloc| matches!(reloc, Reloc::Site { .. });
        assert!(!user.relocs.iter().any(is_site));
    }

    /// The first stub that the unit of one word calls.
    fn first_stub(ctx: Ctx, word: u32) -> Option<Stub> {
        unit(ctx, &[word])
            .relocs
            .iter()
            .find_map(|reloc| match reloc {
                Reloc::Stub { id, .. } => Some(*id),
                _ => None,
            })
    }

    #[test]
    fn only_a_stub_that_returns_is_called() {
        for (word, stub, called) in [
            (0xd500_409f, Stub::Tables, true),
            (0xd538_cc00, Stub::Quick, true),
            (0xd400_0001, Stub::Svc, false),
            (0xd69f_03e0, Stub::Eret, false),
            (0xd508_871f, Stub::Tlbi, false),
            (0xd51b_4403, Stub::SysWrite, false),
        ] {
            let unit = unit(Ctx::EL1, &[word]);
            let at = unit.relocs.iter().find_map(|reloc| match reloc {
                Reloc::Stub { at, id } if *id == stub => Some(*at as usize),
                _ => None,
            });
            let at = at.unwrap();
            // Its address is on the stack all the same.
            let way: &[u8] = if called {
                &[unit::CALL]
            } else {
                &[unit::CALL, 0, 0, 0, 0, unit::JMP]
            };
            assert!(unit.code[..at].ends_with(way), "{stub:?}");
        }
    }

    /// An interrupt between the two would have the instruction started again with a word more on the return stack, and each return from
    /// then on would compare the ARM address with a word that isn't one. Most of these stubs are off the main way.
    #[test]
    fn nothing_is_started_again_between_a_stubs_call_and_its_jump() {
        for word in [
            0xd400_0001, // svc #0
            0xd400_0002, // hvc #0
            0xd503_3b9f, // dsb ish
            0xd508_751f, // ic iallu
            0xd518_2009, // msr ttbr0_el1, x9
            0xd51b_4403, // msr fpcr, x3
            0x1e63_c002, // fcvt with a rare format
            0x4e22_d420, // fadd v0.4s, v1.4s, v2.4s
            0x085f_fc20, // ldaxrb w0, [x1]
            0xc87f_0440, // ldxp x0, x1, [x2]
        ] {
            for ctx in [Ctx::default(), Ctx::EL1] {
                let unit = unit(ctx, &[word]);
                assert_eq!(unit.check(), Ok(()), "{word:#x} in {ctx:?}");
            }
        }
    }

    /// Or an interrupt that comes right behind it would have it done twice, as an acknowledged interrupt that is lost.
    #[test]
    fn what_a_host_does_at_once_is_done_where_it_returns() {
        for word in [
            0xd538_c800, // mrs x0, icc_iar0_el1
            0xd538_cc00, // mrs x0, icc_iar1_el1
            0xd518_c820, // msr icc_eoir0_el1, x0
            0xd518_cc20, // msr icc_eoir1_el1, x0
            0xd518_cba0, // msr icc_sgi1r_el1, x0
            0xd51b_e300, // msr cntv_tval_el0, x0
        ] {
            let unit = unit(Ctx::EL1, &[word]);
            let at = unit.relocs.iter().find_map(|reloc| match reloc {
                Reloc::Stub {
                    at,
                    id: Stub::Quick,
                } => Some(*at),
                _ => None,
            });
            let returns = at.unwrap() + 4;
            let row = unit::locate(&unit.side, returns).unwrap();
            // Or it is the start of the next row already.
            let done = row.host == returns || returns - row.host >= u32::from(row.commit);
            assert!(done, "{word:#x}: {returns} in {row:?}");
            let call = unit::locate(&unit.side, returns - 5).unwrap();
            assert!(
                returns - 5 - call.host < u32::from(call.commit),
                "{word:#x}"
            );
        }
    }

    #[test]
    fn floating_points_registers_are_read_and_written_in_the_unit() {
        // MRS and MSR of FPSR, then of FPCR, which leaves the unit if it changes.
        for (word, stub) in [
            (0xd53b_4423, None),
            (0xd51b_4423, None),
            (0xd53b_4403, None),
            (0xd51b_4403, Some(Stub::SysWrite)),
        ] {
            assert_eq!(first_stub(Ctx::EL1, word), stub, "{word:#x}");
            assert_eq!(first_stub(Ctx::default(), word), stub, "{word:#x}");
        }
    }

    #[test]
    fn maintenance_goes_to_the_stub_of_its_kind() {
        for (word, stub) in [
            (0xd50b_7523, Stub::Ic),   // ic ivau, x3
            (0xd508_751f, Stub::Ic),   // ic iallu
            (0xd508_7803, Stub::At),   // at s1e1r, x3
            (0xd508_831f, Stub::Tlbi), // tlbi vmalle1is
            (0xd508_8323, Stub::Tlbi), // tlbi vae1is, x3
        ] {
            assert_eq!(first_stub(Ctx::EL1, word), Some(stub), "{word:#x}");
        }
        // Whether a program may, the host says.
        for (word, stub) in [
            (0xd50b_7b23, Some(Stub::Dc)), // dc cvau, x3
            (0xd50b_7e23, Some(Stub::Dc)), // dc civac, x3
            (0xd50b_7423, None),           // dc zva, x3
        ] {
            assert_eq!(first_stub(Ctx::default(), word), stub, "{word:#x}");
            assert_eq!(first_stub(Ctx::EL1, word), None, "{word:#x}");
        }
    }
}
