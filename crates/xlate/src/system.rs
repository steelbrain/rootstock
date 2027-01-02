//! System registers and operations, NZCV's own instructions, CRC32, and what is left of pointer signatures
//! that nobody checks (docs/interfaces/translator.md, section 5).
//!
//! What a unit can do itself it does here: read the virtual counter, clear a block, change PAN. All else
//! is asked for, by its word, in `branch`.

use core::mem::offset_of;

use a64::{BarrierOp, FlagOp, Inst, PstateField, Reg, Size, SysOp, SysReg};
use el1::{Absent, Place, timer};
use state::{Cpu, Private, Shown, Vcpu};
use unit::{Ctx, Stub};

use crate::asm::{Alu, Cc, Gpr, Mem, Near, RAX, RCX, RDX, Shift, Wide, Width};
use crate::emit::{Away, Done, Emitter, Uncovered};
use crate::memory::above;
use crate::vop::{VMOVUPS_STORE, VPCLMULQDQ, VPXOR};

/// Fields only the monitor writes, and those that ring 3 has no address for.
const fn shown(field: usize) -> Mem {
    Mem::state(offset_of!(Vcpu, shown) + field)
}
const fn private(field: usize) -> Mem {
    Mem::state(offset_of!(Vcpu, private) + field)
}

/// What `el1` keeps in a word of its own.
const fn place(place: Place) -> Mem {
    private(offset_of!(Private, regs) + 8 * place as usize)
}

/// [`el1::LOOK`]: PSTATE's I and F, if an interrupt may be waiting.
const PENDING: Mem = private(offset_of!(Private, pending));
/// The page tables in use are those from before a write of a TTBR.
pub(crate) const SWITCHED: Mem = private(offset_of!(Private, switched));
const PSTATE: Mem = place(Place::Pstate);
/// Its bits, where SPSR_EL1 has them: SPSel, DAIF, SSBS, UAO and DIT.
const OWN_STACK: i32 = 1;
const DAIF: i32 = 0xf << 6;
const SSBS: i32 = 1 << 12;
const UAO: i32 = 1 << 23;
const DIT: i32 = 1 << 24;
/// The same bit at EL0, which reaches no other of them.
const PROGRAMS_DIT: Mem = Mem::state(offset_of!(Cpu, dit));
/// PAN's, which has a field of its own.
const PAN: u8 = 22;
/// What CurrentEL says at EL1.
const AT_EL1: u64 = 1 << 2;

/// Whether it is a DC of the line at an address that writes it back, drops it, or both. All of this machine
/// sees one memory, so nothing is done about the line; but the address is translated, and may fault.
#[must_use]
pub fn cleans_address(op: SysOp) -> bool {
    matches!(
        (op.op1(), op.crn(), op.crm(), op.op2()),
        (0, 7, 6, 1) | (3, 7, 10..=14, 1)
    )
}

/// The same for the lines of a set.
pub(crate) fn cleans_set(op: SysOp) -> bool {
    matches!(
        (op.op1(), op.crn(), op.crm(), op.op2()),
        (0, 7, 6 | 10 | 14, 2)
    )
}

/// Drops what was made of the line at an address.
pub(crate) const IC_IVAU: SysOp = SysOp::new(3, 7, 5, 1);

/// The operation that zeroes a block, of 64 bytes here.
pub const DC_ZVA: SysOp = SysOp::new(3, 7, 4, 1);

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn system(&mut self, inst: &Inst) -> Done {
        let el1 = self.ctx.has(Ctx::EL1);
        match *inst {
            Inst::Mrs { rt, reg } => match reg {
                // The host has the last reading that any vCPU was given, and programs must not reach that. What came before is done first, as
                // in `virtual_counter`.
                SysReg::CNTVCT_EL0 if self.plan.apart && !el1 => {
                    self.asm.wait_for_all();
                    self.stub(Stub::SysRead);
                    self.write(rt, RAX);
                }
                SysReg::CNTVCT_EL0 => self.virtual_counter(rt),
                // The block is 2^4 words, and EL0 may use DC ZVA.
                SysReg::DCZID_EL0 => {
                    self.asm.mov_imm(RAX, 4);
                    self.write(rt, RAX);
                }
                SysReg::DIT if !el1 => {
                    let to = self.dest(rt, RAX);
                    self.asm.mov(Width::B64, to, PROGRAMS_DIT);
                    self.write(rt, to);
                }
                _ if el1 => self.read_register(rt, reg)?,
                _ => return Err(Uncovered),
            },
            Inst::Msr { reg, rt } if el1 => self.write_register(reg, rt)?,
            Inst::Msr {
                reg: SysReg::DIT,
                rt,
            } => {
                self.copy(Width::B64, RAX, rt);
                self.asm.alu_imm(Width::B32, Alu::And, RAX, DIT);
                self.asm.store(Width::B64, PROGRAMS_DIT, RAX);
            }
            Inst::MsrImm {
                field: PstateField::Dit,
                imm,
            } if !el1 => {
                let value = if imm & 1 != 0 { DIT } else { 0 };
                self.asm.store_imm(Width::B64, PROGRAMS_DIT, value);
            }
            Inst::MsrImm {
                field: PstateField::DaifSet,
                imm,
            } if el1 => {
                let bits = i32::from(imm) << DAIF.trailing_zeros();
                self.asm.alu_imm(Width::B32, Alu::Or, PSTATE, bits);
            }
            Inst::MsrImm {
                field: PstateField::DaifClr,
                imm,
            } if el1 => {
                let bits = i32::from(imm) << DAIF.trailing_zeros();
                if bits & el1::LOOK as i32 != 0 {
                    self.asm.test_imm(Width::B32, PENDING, bits);
                    self.unless_let_in();
                }
                self.asm.alu_imm(Width::B32, Alu::And, PSTATE, !bits);
            }
            Inst::MsrImm {
                field: field @ (PstateField::Dit | PstateField::Ssbs),
                imm,
            } if el1 => {
                let bit = if field == PstateField::Dit { DIT } else { SSBS };
                let (op, bits) = if imm & 1 != 0 {
                    (Alu::Or, bit)
                } else {
                    (Alu::And, !bit)
                };
                self.asm.alu_imm(Width::B32, op, PSTATE, bits);
            }
            Inst::MsrImm {
                field: PstateField::SpSel,
                imm,
            } if el1 => self.select_stack(imm & 1 != 0),
            Inst::MsrImm {
                field: PstateField::Pan,
                imm,
            } if el1 => {
                if imm & 1 == 0 && !self.plan.wide {
                    let start = self.asm.position();
                    // PAN is all that keeps EL1 from the tables of before.
                    self.asm.test_imm(Width::B32, SWITCHED, 1);
                    let first = self.asm.jump_if(Cc::Ne);
                    self.leave(first, Away::Tables(start), false);
                }
                // The field first: whoever comes in between sets AC from it.
                let field = private(offset_of!(Private, pan));
                self.asm.store_imm(Width::B64, field, (imm & 1).into());
                // In a wide machine every access to the low half is done by hand, and that sees the field.
                if !self.plan.wide {
                    self.asm.user_access(imm & 1 == 0);
                }
            }
            // The host finds field and value in the word.
            Inst::MsrImm { .. } => self.stub(Stub::SysWrite),
            Inst::Sys { op: DC_ZVA, rt } => {
                let [zero, ..] = self.vector_scratch();
                let at = self.asked_base(rt, self.apart_from_ask());
                if at != RAX {
                    self.asm.mov(Width::B64, RAX, at);
                }
                self.asm.alu_imm(Width::B64, Alu::And, RAX, -64);
                self.asm.is_asked(RAX);
                self.asm.vector(VPXOR, zero, zero, zero);
                // Whoever comes in between the two leaves the upper half zero (docs/interfaces/rules.md, section 9, rule 2),
                // and gives it back to the second: no state shows a block that is zero in part. Another CPU may see
                // one, as it may on ARM, where a block is no single access.
                for half in [0, 32] {
                    let at = above(Mem::at(RAX, 0), half);
                    self.asm.vector_store(VMOVUPS_STORE.wide(), at, zero);
                }
            }
            // Programs may use them where SCTLR_EL1 lets them, which only the host can see for those.
            Inst::Sys { op, rt } if el1 && cleans_address(op) => {
                let at = self.asked_base(rt, self.apart_from_ask());
                self.asm.zero_extend(Width::B8, RAX, Mem::at(at, 0));
            }
            Inst::Sys { op, .. } if el1 && cleans_set(op) => {}
            Inst::Sys { op: IC_IVAU, rt } if el1 => self.recall(rt),
            Inst::Flag { op: FlagOp::Cfinv } => self.invert_c(),
            Inst::Flag { op: FlagOp::Axflag } => self.flags_as_others_have_them(),
            Inst::Flag { op: FlagOp::Xaflag } => self.flags_from_others(),
            Inst::Rmif { rn, rotate, mask } => self.insert_flags(rn, rotate, mask),
            Inst::Setf { size, rn } => self.flags_of_small(size, rn),
            Inst::Crc32 {
                c: false,
                size,
                rd,
                rn,
                rm,
            } => self.crc32(size, rd, rn, rm),
            Inst::Xpac { data, rd, .. } if rd != Reg::ZR => self.strip(data, rd),
            Inst::Xpac { .. } => {}
            Inst::Pacga { rd, rn, rm } => {
                // Any function will do that tells its operands apart. The low half is zero.
                self.asm.mov_imm(RAX, u32::MAX.into());
                for from in [rn, rm] {
                    let from = self.operand(from, RCX);
                    self.asm.crc32c(Width::B64, RAX, from);
                }
                self.asm.shift(Width::B64, Shift::Shl, RAX, 32);
                self.write(rd, RAX);
            }
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    /// `IC IVAU` at EL1. The host drops all that was made of the page. A kernel does the same for each of the
    /// page's lines, and only then the DSB that finishes them. Without a DSB in between, ARM says nothing
    /// about the order of two of them and a store, so the others are done with the first.
    fn recall(&mut self, rt: Reg) {
        const PAGE: i32 = 4096;
        self.copy(Width::B64, RAX, rt);
        self.asm.mov(Width::B64, RCX, RAX);
        self.asm.alu_imm(Width::B64, Alu::And, RCX, -PAGE);
        let recalled = private(offset_of!(Private, recalled));
        self.asm.alu(Width::B64, Alu::Cmp, RCX, recalled);
        let another = self.asm.jump_if(Cc::Ne);
        self.leave(another, Away::For(Stub::Ic), false);
    }

    /// MRS at EL1 of what is a word of the vCPU.
    fn read_register(&mut self, rt: Reg, register: SysReg) -> Done {
        let field = match register {
            // It has this name for the other stack alone.
            SysReg::SP_EL0 => {
                self.asm.test_imm(Width::B32, PSTATE, OWN_STACK);
                let used = self.asm.jump_if(Cc::E);
                self.asm.mov(Width::B64, RAX, place(Place::SpEl0));
                let back = self.asm.position();
                self.leave(used, Away::Through(Stub::SysRead, back), false);
                self.write(rt, RAX);
                return Ok(());
            }
            SysReg::CURRENTEL => {
                self.asm.mov_imm(RAX, AT_EL1);
                self.write(rt, RAX);
                return Ok(());
            }
            SysReg::PAN => {
                let absent = self.unless_absent(Absent::PAN);
                self.asm
                    .mov(Width::B64, RAX, private(offset_of!(Private, pan)));
                self.asm.shift(Width::B32, Shift::Shl, RAX, PAN);
                let back = self.asm.position();
                self.leave(absent, Away::Through(Stub::SysRead, back), false);
                self.write(rt, RAX);
                return Ok(());
            }
            SysReg::UAO => {
                let absent = self.unless_absent(Absent::UAO);
                self.asm.mov(Width::B32, RAX, PSTATE);
                self.asm.alu_imm(Width::B32, Alu::And, RAX, UAO);
                let back = self.asm.position();
                self.leave(absent, Away::Through(Stub::SysRead, back), false);
                self.write(rt, RAX);
                return Ok(());
            }
            // The handler of its interrupt reads it, and that finds the line high.
            SysReg::CNTV_CTL_EL0 => {
                self.asm.mov(Width::B64, RAX, place(Place::CntvCtl));
                self.asm.test_imm(Width::B32, RAX, timer::ENABLE as i32);
                let off = self.asm.skip_if(Cc::E);
                let lines = place(Place::TimerLines);
                self.asm
                    .test_imm(Width::B32, lines, timer::VIRTUAL_LINE as i32);
                let unknown = self.asm.jump_if(Cc::E);
                self.asm
                    .alu_imm(Width::B32, Alu::Or, RAX, timer::MET as i32);
                self.asm.land(off);
                let back = self.asm.position();
                self.leave(unknown, Away::Through(Stub::SysRead, back), false);
                self.write(rt, RAX);
                return Ok(());
            }
            SysReg::DAIF | SysReg::DIT | SysReg::SSBS | SysReg::SPSEL => {
                let bits = match register {
                    SysReg::DAIF => DAIF,
                    SysReg::DIT => DIT,
                    SysReg::SSBS => SSBS,
                    _ => OWN_STACK,
                };
                self.asm.mov(Width::B32, RAX, PSTATE);
                self.asm.alu_imm(Width::B32, Alu::And, RAX, bits);
                self.write(rt, RAX);
                return Ok(());
            }
            _ => el1::plain(register).ok_or(Uncovered)?.offset,
        };
        let to = self.dest(rt, RAX);
        self.asm.mov(Width::B64, to, Mem::state(field));
        self.write(rt, to);
        Ok(())
    }

    /// MSR, the same.
    fn write_register(&mut self, register: SysReg, rt: Reg) -> Done {
        match register {
            SysReg::SP_EL0 => {
                self.copy(Width::B64, RAX, rt);
                self.asm.test_imm(Width::B32, PSTATE, OWN_STACK);
                let used = self.asm.jump_if(Cc::E);
                self.leave(used, Away::Through(Stub::SysWrite, 0), false);
                self.asm.store(Width::B64, place(Place::SpEl0), RAX);
            }
            SysReg::UAO => {
                self.copy(Width::B64, RAX, rt);
                let absent = self.unless_absent(Absent::UAO);
                self.leave(absent, Away::Through(Stub::SysWrite, 0), false);
                // To set it asks for something that nobody does, and the host tells of it.
                self.asm.test_imm(Width::B32, RAX, UAO);
                let sets = self.asm.jump_if(Cc::Ne);
                self.leave(sets, Away::Through(Stub::SysWrite, 0), false);
                self.asm.alu_imm(Width::B32, Alu::And, PSTATE, !UAO);
            }
            SysReg::DAIF | SysReg::DIT | SysReg::SSBS => {
                self.copy(Width::B64, RAX, rt);
                let bits = match register {
                    SysReg::DIT => DIT,
                    SysReg::SSBS => SSBS,
                    _ => {
                        // A kernel mostly puts back what kept them out already.
                        self.asm.mov(Width::B32, RCX, RAX);
                        self.asm.not(Width::B32, RCX);
                        self.asm.test(Width::B32, PENDING, RCX);
                        self.unless_let_in();
                        DAIF
                    }
                };
                self.asm.mov(Width::B32, RCX, PSTATE);
                // The bits of the one, but for those of the other that differ and count.
                self.asm.alu(Width::B32, Alu::Xor, RAX, RCX);
                self.asm.alu_imm(Width::B32, Alu::And, RAX, bits);
                self.asm.alu(Width::B32, Alu::Xor, RAX, RCX);
                self.asm.store(Width::B32, PSTATE, RAX);
            }
            SysReg::TTBR0_EL1 | SysReg::TTBR1_EL1 => self.switch_tables(register, rt)?,
            // A kernel's only timer, which it mostly puts off.
            SysReg::CNTV_TVAL_EL0 => {
                self.count_now();
                self.asm.mov(Width::B64, RDX, RAX);
                // Where the stub looks for it.
                self.copy(Width::B64, RAX, rt);
                self.asm.sign_extend(Width::B64, Width::B32, RCX, RAX);
                self.asm.alu(Width::B64, Alu::Add, RDX, RCX);
                let stub = self.quick_or(register.0, Stub::SysWrite);
                self.asm
                    .alu(Width::B64, Alu::Cmp, RDX, place(Place::TimerFrom));
                let hosts = self.asm.jump_if(Cc::B);
                self.leave(hosts, Away::Through(stub, 0), false);
                self.asm.store(Width::B64, place(Place::CntvCval), RDX);
            }
            _ => {
                let plain = el1::plain(register).ok_or(Uncovered)?;
                let to = Mem::state(plain.offset);
                if plain.asks == u64::MAX {
                    return Err(Uncovered);
                }
                if plain.writable == u64::MAX && plain.asks == 0 {
                    let from = self.read(rt, RAX);
                    self.asm.store(Width::B64, to, from);
                    return Ok(());
                }
                self.copy(Width::B64, RAX, rt);
                if plain.asks != 0 {
                    self.asm.mov(Width::B64, RCX, RAX);
                    self.asm.alu(Width::B64, Alu::Xor, RCX, to);
                    self.masked(RCX, plain.asks);
                    let asks = self.asm.jump_if(Cc::Ne);
                    self.leave(asks, Away::Through(Stub::SysWrite, 0), false);
                }
                self.masked(RAX, plain.writable);
                if plain.ones != 0 {
                    self.asm.mov_imm(RDX, plain.ones);
                    self.asm.alu(Width::B64, Alu::Or, RAX, RDX);
                }
                self.asm.store(Width::B64, to, RAX);
            }
        }
        Ok(())
    }

    /// `MSR` of a TTBR, which is only noted, if nothing of the low half can be reached before the host sees to it:
    /// at the next `MSR PAN, #0`, LDTR or STTR, fault, `ERET` or whatever else leaves translated code. A kernel
    /// writes three in a row for one switch, with an empty table in the middle.
    fn switch_tables(&mut self, register: SysReg, rt: Reg) -> Done {
        let plain = el1::plain(register).ok_or(Uncovered)?;
        let to = Mem::state(plain.offset);
        self.copy(Width::B64, RAX, rt);
        let may = private(offset_of!(Private, may_switch));
        self.asm.mov(Width::B64, RCX, may);
        let pan = private(offset_of!(Private, pan));
        self.asm.alu(Width::B64, Alu::And, RCX, pan);
        let hosts = self.asm.jump_if(Cc::E);
        self.leave(hosts, Away::Through(Stub::SysWrite, 0), false);
        self.asm
            .alu_imm(Width::B64, Alu::And, RAX, plain.writable as i32);
        self.asm.store(Width::B64, to, RAX);
        // An interrupt may come between any two of these, and the host writes the others as it lets this go on.
        // Up to here nothing has happened for it, and from here on it sees to the tables.
        self.asm.store_imm(Width::B64, SWITCHED, 1);
        // Now all LDTR and STTR are by hand, and an IC of the same address is another page's.
        let low_end = private(offset_of!(Private, low_end));
        self.asm.store_imm(Width::B64, low_end, 0);
        let recalled = private(offset_of!(Private, recalled));
        self.asm
            .store_imm(Width::B64, recalled, Private::NO_PAGE as i32);
        Ok(())
    }

    /// `register &= bits`, with the flags of the result. Uses `rdx`.
    fn masked(&mut self, register: Gpr, bits: u64) {
        if let Ok(bits) = u32::try_from(bits) {
            self.asm
                .alu_imm(Width::B32, Alu::And, register, bits as i32);
        } else {
            self.asm.mov_imm(RDX, bits);
            self.asm.alu(Width::B64, Alu::And, register, RDX);
        }
    }

    /// Before a change of PSTATE.DAIF, behind a test of what it lets in and [`PENDING`]: the host makes it if
    /// one may be waiting that is let in. Only an interrupt of the host's makes one wait, and that leaves the
    /// unit, or has this instruction start again.
    fn unless_let_in(&mut self) {
        let waits = self.asm.jump_if(Cc::Ne);
        self.leave(waits, Away::Through(Stub::SysWrite, 0), false);
    }

    /// The jump that is taken if this CPU doesn't have what the bit is for. The host knows what follows.
    fn unless_absent(&mut self, bit: u32) -> Near {
        self.asm
            .test_imm(Width::B32, place(Place::Absent), bit as i32);
        self.asm.jump_if(Cc::Ne)
    }

    /// `MSR SPSel`: SP is another register from here on.
    fn select_stack(&mut self, own: bool) {
        let [to, from] = if own {
            [Place::SpEl1, Place::SpEl0]
        } else {
            [Place::SpEl0, Place::SpEl1]
        };
        self.asm.test_imm(Width::B32, PSTATE, OWN_STACK);
        let same = self.asm.skip_if(if own { Cc::Ne } else { Cc::E });
        self.asm.mov(Width::B64, RAX, place(to));
        let before = self.read(Reg::SP, RCX);
        self.asm.store(Width::B64, place(from), before);
        self.write(Reg::SP, RAX);
        self.asm.alu_imm(Width::B32, Alu::Xor, PSTATE, OWN_STACK);
        self.asm.land(same);
    }

    /// `(time stamp counter * cntvct_mul >> 32) + cntvct_offset`.
    ///
    /// The CPU may read its counter before an earlier load, and after a later one. ARM's may as well, but
    /// not over an ISB. So LFENCE stands before each reading, whether or not there is an ISB, and behind a
    /// reading at the next ISB.
    fn virtual_counter(&mut self, rt: Reg) {
        let before = self.here().checked_sub(1);
        let isb = before
            .filter(|&before| self.is_isb_before(before) && self.ordered_since(before).is_none());
        match isb {
            Some(isb) => self.count_on_since(self.steps()[isb].word),
            None => self.asm.wait_for_all(),
        }
        self.count_now();
        self.write(rt, RAX);
    }

    /// The counter into RAX, by RDX.
    fn count_now(&mut self) {
        self.asm.rdtsc();
        self.asm.shift(Width::B64, Shift::Shl, RDX, 32);
        self.asm.alu(Width::B64, Alu::Or, RAX, RDX);
        let mul = shown(offset_of!(Shown, cntvct_mul));
        self.asm.wide(Width::B64, Wide::Mul, mul);
        self.asm.shift(Width::B64, Shift::Shr, RAX, 32);
        self.asm.shift(Width::B64, Shift::Shl, RDX, 32);
        self.asm.alu(Width::B64, Alu::Or, RAX, RDX);
        let offset = shown(offset_of!(Shown, cntvct_offset));
        self.asm.alu(Width::B64, Alu::Add, RAX, offset);
        if self.plan.apart {
            self.raise();
        }
    }

    /// The counter in RAX raised to the last one that any vCPU was given, by RDX. Where another vCPU is given one in between, this takes that:
    /// it was read meanwhile. Signed, as a vCPU that is behind may be below zero at the start.
    fn raise(&mut self) {
        let given = Mem::state(state::GIVEN);
        self.asm.mov(Width::B64, RDX, RAX);
        self.asm.mov(Width::B64, RAX, given);
        self.asm.alu(Width::B64, Alu::Cmp, RDX, RAX);
        let is_behind = self.asm.skip_if(Cc::Le);
        self.asm.lock_cmpxchg(Width::B64, given, RDX);
        let another = self.asm.skip_if(Cc::Ne);
        self.asm.mov(Width::B64, RAX, RDX);
        self.asm.land(another);
        self.asm.land(is_behind);
    }

    /// What an ISB does for a reading of the counter before it, unless another has.
    pub(crate) fn order_the_counter(&mut self) {
        match self.ordered_since(self.here()) {
            Some(before) => self.count_on_since(before),
            None => self.asm.wait_for_all(),
        }
    }

    /// The word of the ISB before the one at this step, if there is no reading of the counter in between: this one has nothing to
    /// do then. What came before the block is not known: it may be another unit's. Behind a conditional branch a kernel may have it
    /// to keep the CPU from running ahead on a guess, which the one in front of the branch does nothing about.
    fn ordered_since(&self, isb: usize) -> Option<u32> {
        let mut at = isb;
        while let Some(before) = at.checked_sub(1).filter(|_| !self.steps()[at].leader) {
            match self.steps()[before].inst {
                Inst::Mrs {
                    reg: SysReg::CNTVCT_EL0,
                    ..
                }
                | Inst::BCond { .. }
                | Inst::Cbz { .. }
                | Inst::Tbz { .. } => return None,
                Inst::Barrier {
                    op: BarrierOp::Isb, ..
                } => return Some(self.steps()[before].word),
                _ => at = before,
            }
        }
        None
    }

    /// Whether this step is an ISB that nothing but the next one follows.
    fn is_isb_before(&self, at: usize) -> bool {
        let isb = matches!(
            self.steps()[at].inst,
            Inst::Barrier {
                op: BarrierOp::Isb,
                ..
            }
        );
        isb && !self.steps()[at + 1].leader
    }

    /// A scratch register that [`Emitter::ask`] doesn't need, or `rax` where nobody asks.
    fn apart_from_ask(&self) -> Gpr {
        if self.plan.wide { RCX } else { RAX }
    }

    /// XPACI and XPACD: bits 63 to 47 become bit 55, but for a tag of data in the low half, which stays. In a wide machine an address has
    /// one bit more.
    ///
    /// As no pointer gets a signature, most have them all the same already, and nothing is to be done. A
    /// kernel also asks it of what it has packed into a pointer.
    fn strip(&mut self, data: bool, rd: Reg) {
        let bits = if self.plan.wide { 48 } else { 47 };
        if self.is_again() {
            let address = (1_u64 << bits) - 1;
            const TAG: u64 = 0xff << 56;
            let tag = data && self.ctx.has(Ctx::TBI);
            let from = self.read(rd, RAX);
            self.asm.mov(Width::B64, RCX, from);
            self.asm.shift(Width::B64, Shift::Shl, RCX, 8);
            self.asm.shift(Width::B64, Shift::Sar, RCX, 63);
            self.asm.shift(Width::B64, Shift::Shl, RCX, bits);
            // In the high half all of them get set, those of a tag too.
            self.asm
                .mov_imm(RDX, if tag { address | TAG } else { address });
            self.asm.alu(Width::B64, Alu::And, RDX, from);
            self.asm.alu(Width::B64, Alu::Or, RDX, RCX);
            return self.write(rd, RDX);
        }
        let from = self.operand(rd, RAX);
        self.asm.mov(Width::B64, RAX, from);
        if self.ctx.has(Ctx::EL1) {
            // The kernel's own have them all set: from -1 and 0 to 0 and 1.
            self.asm.shift(Width::B64, Shift::Sar, RAX, bits);
            self.asm.alu_imm(Width::B32, Alu::Add, RAX, 1);
            self.asm.alu_imm(Width::B32, Alu::Cmp, RAX, 1);
            self.again_if(Cc::A);
        } else {
            self.asm.shift(Width::B64, Shift::Shr, RAX, bits);
            self.again_if(Cc::Ne);
        }
    }

    /// CRC32B to CRC32X. The data's bits, those of the old value added to the first 32, are a polynomial
    /// with its highest power in bit 0. Times x^32 and modulo the CRC's, that is the new value.
    fn crc32(&mut self, size: Size, rd: Reg, rn: Reg, rm: Reg) {
        let [x, ..] = self.vector_scratch();
        // Both as 32 bits or less: what is above must not reach the result.
        self.copy(Width::B32, RAX, rn);
        let data = if size == Size::D {
            Width::B64
        } else {
            Width::B32
        };
        self.copy(data, RDX, rm);
        self.asm.alu(Width::B64, Alu::Xor, RDX, RAX);
        if size != Size::D {
            // The data ends at bit 63, and what was above it goes.
            let above = 64 - size.bits() as u8;
            self.asm.shift(Width::B64, Shift::Shl, RDX, above);
        }
        self.asm.low_from(x, RDX);
        let both = self.asm.constant(crc::CONSTANTS);
        self.asm.vector_imm(VPCLMULQDQ, x, x, both, 0x00);
        self.asm.vector_imm(VPCLMULQDQ, x, x, both, 0x10);
        self.asm.high_half(RDX, x);
        if matches!(size, Size::B | Size::H) {
            // The bits of the old value that this data does not reach yet.
            self.asm
                .shift(Width::B32, Shift::Shr, RAX, size.bits() as u8);
            self.asm.alu(Width::B32, Alu::Xor, RDX, RAX);
        }
        self.write(rd, RDX);
    }
}

/// Division by the polynomial of CRC-32 as two multiplications without carries (Barrett's reduction),
/// on numbers whose bits are in reverse.
mod crc {
    /// The polynomial without x^32, x^31 in bit 0.
    const POLYNOMIAL: u32 = 0xedb8_8320;

    /// For the first multiplication, whose low 64 bits are the quotient; and for the second, of whose
    /// high 64 bits the low 32 are the rest.
    pub(super) const CONSTANTS: u128 = quotient() as u128 | (divisor() as u128) << 64;

    /// The whole polynomial, x^32 in bit 0.
    const fn divisor() -> u64 {
        (POLYNOMIAL as u64) << 1 | 1
    }

    /// The highest 64 bits of x^96 divided by the polynomial, x^64 in bit 0.
    const fn quotient() -> u64 {
        // The rest so far, x^31 in bit 0; the first step of the division leaves the polynomial's own.
        let mut rest = POLYNOMIAL;
        let mut quotient = 1;
        let mut bit = 1;
        while bit < 64 {
            let one = rest & 1;
            quotient |= (one as u64) << bit;
            rest = rest >> 1 ^ if one == 1 { POLYNOMIAL } else { 0 };
            bit += 1;
        }
        quotient
    }
}

/// NZCV's rarer instructions, on the saved form. A program that has them in its loops would leave for the runtime at each.
impl Emitter<'_> {
    /// AXFLAG: a comparison of numbers as other CPUs tell of it. A NaN counts as below and as equal.
    fn flags_as_others_have_them(&mut self) {
        if self.compared_as_x86() {
            return;
        }
        if !self.have_saved() {
            return;
        }
        let flags = Mem::state(offset_of!(Cpu, flags));
        self.asm.mov(Width::B32, RCX, flags);
        // V goes to Z and to the inverse of C.
        self.asm.mov(Width::B32, RAX, RCX);
        self.asm.alu_imm(Width::B32, Alu::And, RAX, 1);
        self.asm.mov(Width::B32, RDX, RAX);
        self.asm.shift(Width::B32, Shift::Shl, RDX, 6);
        self.asm.alu(Width::B32, Alu::Or, RAX, RDX);
        self.asm.shift(Width::B32, Shift::Shl, RAX, 8);
        self.asm
            .alu_imm(Width::B32, Alu::And, RCX, saved::ZERO | saved::BORROW);
        self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
        self.asm.store(Width::B32, flags, RAX);
        self.flags_are_saved();
    }

    /// XAFLAG, the other way.
    fn flags_from_others(&mut self) {
        if !self.have_saved() {
            return;
        }
        let flags = Mem::state(offset_of!(Cpu, flags));
        self.asm.mov(Width::B32, RCX, flags);
        // With "not C" and Z as the bits 0 and 6 of `ecx`: N = !C & !Z, Z = Z & C, C = C | Z, V = !C & Z.
        self.asm.shift(Width::B32, Shift::Shr, RCX, 8);
        self.asm.alu_imm(Width::B32, Alu::And, RCX, 1 << 6 | 1);
        // Both as bits 0 of `eax`, which is Z, and `ecx`, which is "not C".
        self.asm.mov(Width::B32, RAX, RCX);
        self.asm.shift(Width::B32, Shift::Shr, RAX, 6);
        self.asm.alu_imm(Width::B32, Alu::And, RCX, 1);
        // `edx` has V: both of them. What `eax` and `ecx` have without it is Z, and "not C", which is N too.
        self.asm.mov(Width::B32, RDX, RAX);
        self.asm.alu(Width::B32, Alu::And, RDX, RCX);
        self.asm.alu(Width::B32, Alu::Xor, RAX, RDX);
        self.asm.alu(Width::B32, Alu::Xor, RCX, RDX);
        self.asm.shift(Width::B32, Shift::Shl, RAX, 14);
        self.asm.alu(Width::B32, Alu::Or, RAX, RDX);
        self.asm.shift(Width::B32, Shift::Shl, RCX, 8);
        self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
        self.asm.shift(Width::B32, Shift::Shl, RCX, 7);
        self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
        self.asm.store(Width::B32, flags, RAX);
        self.flags_are_saved();
    }

    /// RMIF: some of the flags from four bits of a register.
    fn insert_flags(&mut self, rn: Reg, rotate: u8, mask: u8) {
        if !self.have_saved() {
            return;
        }
        self.copy(Width::B64, RCX, rn);
        if rotate != 0 {
            self.asm.shift(Width::B64, Shift::Ror, RCX, rotate);
        }
        let flags = Mem::state(offset_of!(Cpu, flags));
        self.asm.mov(Width::B32, RAX, flags);
        let [n, z, c, v] = [8, 4, 2, 1].map(|bit| mask & bit != 0);
        let kept = [
            (n, saved::SIGN),
            (z, saved::ZERO),
            (c, saved::BORROW),
            (v, saved::OVERFLOW),
        ]
        .into_iter()
        .fold(
            !0,
            |kept, (is_new, bit)| if is_new { kept & !bit } else { kept },
        );
        self.asm.alu_imm(Width::B32, Alu::And, RAX, kept);
        // N and Z are as far apart in both, C is there as its inverse, and V is the lowest bit in both.
        for (is_new, bits, by) in [(n || z, i32::from(mask & 0b1100), 12), (c, 2, 7)] {
            if is_new {
                self.asm.mov(Width::B32, RDX, RCX);
                if bits == 2 {
                    self.asm.not(Width::B32, RDX);
                }
                self.asm.alu_imm(Width::B32, Alu::And, RDX, bits);
                self.asm.shift(Width::B32, Shift::Shl, RDX, by);
                self.asm.alu(Width::B32, Alu::Or, RAX, RDX);
            }
        }
        if v {
            self.asm.alu_imm(Width::B32, Alu::And, RCX, 1);
            self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
        }
        self.asm.store(Width::B32, flags, RAX);
        self.flags_are_saved();
    }

    /// SETF8 and SETF16: N, Z and V of a small number, the bit above it telling of overflow.
    fn flags_of_small(&mut self, size: Size, rn: Reg) {
        if !self.have_saved() {
            return;
        }
        self.copy(Width::B32, RAX, rn);
        // SF and ZF are the number's then, and CF is the last bit that went out, the one above it.
        self.asm
            .shift(Width::B32, Shift::Shl, RAX, 32 - size.bits() as u8);
        self.asm.flags_to_ax();
        self.asm.mov(Width::B32, RCX, RAX);
        self.asm
            .alu_imm(Width::B32, Alu::And, RAX, saved::SIGN | saved::ZERO);
        self.asm.mov(Width::B32, RDX, RCX);
        self.asm.shift(Width::B32, Shift::Shr, RDX, 7);
        self.asm.alu(Width::B32, Alu::Xor, RCX, RDX);
        self.asm.shift(Width::B32, Shift::Shr, RCX, 8);
        self.asm.alu_imm(Width::B32, Alu::And, RCX, 1);
        self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
        let flags = Mem::state(offset_of!(Cpu, flags));
        self.asm.mov(Width::B32, RCX, flags);
        let others = !(saved::SIGN | saved::ZERO | saved::OVERFLOW);
        self.asm.alu_imm(Width::B32, Alu::And, RCX, others);
        self.asm.alu(Width::B32, Alu::Or, RAX, RCX);
        self.asm.store(Width::B32, flags, RAX);
        self.flags_are_saved();
    }
}

/// The bits of the saved form, as [`Emitter::saved_to_arm`] says them.
mod saved {
    pub(super) const SIGN: i32 = 1 << 15;
    pub(super) const ZERO: i32 = 1 << 14;
    pub(super) const BORROW: i32 = 1 << 8;
    pub(super) const OVERFLOW: i32 = 1 << 0;
}

#[cfg(test)]
mod tests {
    use alloc::string::String;

    use state::{Features, Plan};
    use unit::{NoPeek, Unit};

    use super::*;
    use crate::{Request, translate};

    const LFENCE: &[u8] = &[0x0f, 0xae, 0xe8];
    const RDTSC: &[u8] = &[0x0f, 0x31];

    /// The order in which a unit of these words has pieces of code that stand for these letters.
    fn order(ctx: Ctx, words: &[u32], pieces: &[(&[u8], char)]) -> String {
        let plan = Plan::new(Features::default());
        order_by(&plan, ctx, words, pieces)
    }

    fn order_by(plan: &Plan, ctx: Ctx, words: &[u32], pieces: &[(&[u8], char)]) -> String {
        let mut unit = Unit::default();
        let request = Request {
            words,
            entry: 0,
            ctx,
            tagged: &[],
            ends: &unit::Words::NONE,
            splits: &unit::Words::NONE,
            plan,
            limit: 100,
        };
        translate(&request, &mut NoPeek, &mut unit);
        let places = 0..unit.code.len();
        let seen = places.filter_map(|at| {
            let mut all = pieces.iter();
            all.find(|(piece, _)| unit.code[at..].starts_with(piece))
        });
        seen.map(|(_, letter)| letter).collect()
    }

    fn fences_and_readings(words: &[u32]) -> String {
        order(Ctx(0), words, &[(LFENCE, 'F'), (RDTSC, 'R')])
    }

    /// An interrupt between the two is too seldom for a test that waits for it: the host would see to the
    /// tables of before, and never to the new ones.
    #[test]
    fn a_write_of_a_ttbr_is_done_first_and_noted_behind_that() {
        const TTBR0: u32 = 0xd518_2000; // msr TTBR0_EL1, x0
        const TTBR1: u32 = 0xd518_2020;
        const RET: u32 = 0xd65f_03c0;
        let word = |offset: usize| (offset as i32 - state::BIAS as i32).to_le_bytes();
        let of = |register| word(el1::plain(register).unwrap().offset);
        let private = |field: usize| word(offset_of!(Vcpu, private) + field);
        let noted = private(offset_of!(Private, switched));
        let closed = private(offset_of!(Private, low_end));
        for (write, register) in [(TTBR0, SysReg::TTBR0_EL1), (TTBR1, SysReg::TTBR1_EL1)] {
            let pieces = [(&of(register)[..], 'W'), (&noted, 'N'), (&closed, 'C')];
            assert_eq!(order(Ctx::EL1, &[write, RET], &pieces), "WNC");
        }
    }

    /// No timing shows it: what would go wrong is some ten cycles long.
    #[test]
    fn a_reading_of_the_counter_stays_between_the_isbs_around_it() {
        const READ: u32 = 0xd53b_e040; // mrs x0, CNTVCT_EL0
        const ISB: u32 = 0xd503_3fdf;
        const LOAD: u32 = 0xf940_0022; // ldr x2, [x1]
        const DMB: u32 = 0xd503_39bf; // dmb ishld
        const SKIP: u32 = 0xb400_0040; // cbz x0, 2
        const AWAY: u32 = 0xb400_0800; // cbz x0, 64
        const CALL: u32 = 0x9400_0004; // bl 4
        const RET: u32 = 0xd65f_03c0;
        for (words, seen) in [
            // A load before it: the reading waits, with an ISB or without.
            (&[LOAD, READ, RET][..], "FR"),
            (&[LOAD, ISB, READ, RET], "FR"),
            // A load behind it, and an ISB between.
            (&[READ, ISB, LOAD, RET], "FRF"),
            (&[READ, DMB, LOAD, ISB, LOAD, RET], "FRF"),
            (&[READ, LOAD, RET], "FR"),
            // Of several, the first is enough.
            (&[READ, ISB, LOAD, ISB, LOAD, RET], "FRF"),
            // The second reading has the ISB's.
            (&[READ, ISB, READ, RET], "FRFR"),
            (&[LOAD, ISB, ISB, READ, RET], "FFR"),
            // Behind a branch, a call or an entry, another block may have read it.
            (&[READ, SKIP, LOAD, ISB, LOAD, RET], "FRF"),
            (&[CALL, ISB, LOAD, RET, RET], "F"),
            // A guess of where the branch goes ends at the second.
            (&[ISB, AWAY, ISB, LOAD, RET], "FF"),
            (&[ISB, LOAD, RET], "F"),
        ] {
            assert_eq!(fences_and_readings(words), seen, "{words:08x?}");
        }
    }
    /// On a host whose counters stand apart a kernel's reading is raised to the last one that any vCPU was given. A program must not reach that, so
    /// it has no reading of its own: nothing but the way to the host, behind the loads before it.
    #[test]
    fn where_the_hosts_counters_stand_apart_only_a_kernel_reads_its_own() {
        const READ: u32 = 0xd53b_e040; // mrs x0, CNTVCT_EL0
        const LOAD: u32 = 0xf940_0022; // ldr x2, [x1]
        const RET: u32 = 0xd65f_03c0;
        let given = (state::GIVEN as i32 - state::BIAS as i32).to_le_bytes();
        let plan = Plan::new(Features::default());
        let seen = |plan: &Plan, ctx| {
            let pieces = [(LFENCE, 'F'), (RDTSC, 'R'), (&given[..], 'G')];
            order_by(plan, ctx, &[LOAD, READ, RET], &pieces)
        };
        assert_eq!([Ctx(0), Ctx::EL1].map(|ctx| seen(&plan, ctx)), ["FR", "FR"]);
        let apart = plan.when_apart();
        assert_eq!(
            [Ctx(0), Ctx::EL1].map(|ctx| seen(&apart, ctx)),
            ["F", "FRGG"]
        );
    }
}
