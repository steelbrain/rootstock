//! Exceptions: into EL1, and back by `eret`.

use a64::{HintOp, Inst, SysOp, decode};
use gic::Kicks;
use state::{Cpu, Flags, Ready, Vcpu, to_arm};
use unit::{Ctx, FlagsAt};

use crate::access::{Access, Fault, Leaf};
use crate::identity::Absent;
use crate::interrupt::{LOOK, kicked};
use crate::place::{
    self, Place, at_el1, follow_debugger, go, psr, renew_debugging, sctlr, set_pstate, tcr,
};
use crate::registers::{self, Why, check, check_field};
use crate::{Machine, timer};

/// Why a vCPU goes to EL1, but for interrupts. `cpu.pc` is the address of the instruction that does it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trap {
    /// With their immediates.
    Svc(u16),
    Brk(u16),
    /// `cpu.pc` is behind the one instruction that was to be done: this word, if that is known.
    Step(Option<u32>),
    /// `cpu.pc` is one of [`breakpoints`](crate::breakpoints), and the instruction can be fetched.
    Breakpoint,
    /// The word is undefined, or not allowed here: a register, an operation or `wfi` that the kernel keeps
    /// from programs, or floating point while it is off. Which of these is found out from the word.
    Undefined(u32),
    /// An instruction of floating point or vectors, while they are off: `Ctx::FP_TRAPPED`.
    FloatTrapped,
    /// The instruction cannot be fetched, with [`Fault::status`], or the code of an external abort.
    Fetch(u8),
    /// `cpu.pc` is not a multiple of 4.
    MisalignedPc,
    /// The stack pointer is not a multiple of 16 where it must be.
    MisalignedSp,
    /// A load or a store at `va`, the first address that fails. For an atomic, `write` is false if a
    /// load would have failed in the same way.
    Data {
        va: u64,
        write: bool,
        fault: Fault,
    },
    /// The same for `DC` and `IC` by address.
    Maintenance {
        va: u64,
        fault: Fault,
    },
    /// An access whose address is not aligned as its instruction wants it.
    Unaligned {
        va: u64,
        write: bool,
    },
    /// A load or a store that would work, but [is watched](crate::watched), which says the address too.
    Watchpoint {
        va: u64,
        write: bool,
    },
    /// Nothing answers at the physical address behind `va`.
    External {
        va: u64,
        write: bool,
    },
}

/// The exception classes of ESR_EL1.
mod class {
    pub(super) const UNKNOWN: u64 = 0x00;
    pub(super) const WAIT: u64 = 0x01;
    pub(super) const FP: u64 = 0x07;
    pub(super) const ILLEGAL_STATE: u64 = 0x0e;
    pub(super) const SVC: u64 = 0x15;
    pub(super) const SYSTEM: u64 = 0x18;
    pub(super) const FETCH: u64 = 0x20;
    pub(super) const MISALIGNED_PC: u64 = 0x22;
    pub(super) const DATA: u64 = 0x24;
    pub(super) const MISALIGNED_SP: u64 = 0x26;
    pub(super) const BREAKPOINT: u64 = 0x30;
    pub(super) const STEP: u64 = 0x32;
    pub(super) const WATCHPOINT: u64 = 0x34;
    pub(super) const BRK: u64 = 0x3c;
}

/// Fault status codes that no walk gives.
const EXTERNAL: u64 = 0b01_0000;
const ALIGNMENT: u64 = 0b10_0001;
/// ISS of a data abort: it was a write, and it was maintenance.
const WRITE: u64 = 1 << 6;
const MAINTENANCE: u64 = 1 << 8;
/// ISS of a trap that AArch32 has with conditions: always.
const ALWAYS: u64 = 1 << 24 | 0b1110 << 20;

/// The status code of an exception for a debugger.
const DEBUG: u64 = 0b10_0010;
/// ISS of a step: that EX is known, and EX, which says that the instruction was a load-exclusive.
const STEPPED_KNOWN: u64 = 1 << 24;
const STEPPED_EXCLUSIVE: u64 = 1 << 6;

/// All instructions have 32 bits.
const fn syndrome(class: u64, iss: u64) -> u64 {
    class << 26 | 1 << 25 | iss
}

/// Takes an exception. The address of its vector is given, and is in `cpu.pc`.
pub fn raise(vcpu: &mut Vcpu, trap: Trap) -> u64 {
    // Aborts have a class for each level they come from.
    let abort = |class: u64| class | u64::from(at_el1(vcpu));
    let write_bit = |write: bool| if write { WRITE } else { 0 };
    let pc = vcpu.cpu.pc;
    let (esr, far) = match trap {
        Trap::Svc(immediate) => (syndrome(class::SVC, immediate.into()), None),
        Trap::Brk(immediate) => (syndrome(class::BRK, immediate.into()), None),
        Trap::Step(word) => {
            let of = |word| match decode(word) {
                Inst::LoadEx { .. } | Inst::LoadExPair { .. } => STEPPED_KNOWN | STEPPED_EXCLUSIVE,
                _ => STEPPED_KNOWN,
            };
            let iss = DEBUG | word.map_or(0, of);
            (syndrome(abort(class::STEP), iss), None)
        }
        Trap::Breakpoint => (syndrome(abort(class::BREAKPOINT), DEBUG), None),
        Trap::Watchpoint { va, write } => (
            syndrome(abort(class::WATCHPOINT), write_bit(write) | DEBUG),
            Some(va),
        ),
        Trap::Undefined(word) => (undefined(vcpu, word), None),
        Trap::FloatTrapped => (syndrome(class::FP, ALWAYS), None),
        Trap::Fetch(status) => (syndrome(abort(class::FETCH), status.into()), Some(pc)),
        Trap::MisalignedPc => (syndrome(class::MISALIGNED_PC, 0), Some(pc)),
        Trap::MisalignedSp => (syndrome(class::MISALIGNED_SP, 0), None),
        Trap::Data { va, write, fault } => {
            let iss = write_bit(write) | u64::from(fault.status());
            (syndrome(abort(class::DATA), iss), Some(va))
        }
        Trap::Maintenance { va, fault } => {
            let iss = MAINTENANCE | WRITE | u64::from(fault.status());
            (syndrome(abort(class::DATA), iss), Some(va))
        }
        Trap::Unaligned { va, write } => (
            syndrome(abort(class::DATA), write_bit(write) | ALIGNMENT),
            Some(va),
        ),
        Trap::External { va, write } => (
            syndrome(abort(class::DATA), write_bit(write) | EXTERNAL),
            Some(va),
        ),
    };
    let from = if matches!(trap, Trap::Svc(_)) {
        pc.wrapping_add(4)
    } else {
        pc
    };
    synchronous(vcpu, esr, far, from)
}

fn synchronous(vcpu: &mut Vcpu, esr: u64, far: Option<u64>, from: u64) -> u64 {
    Place::Esr.set(vcpu, esr);
    if let Some(far) = far {
        Place::Far.set(vcpu, far);
    }
    enter(vcpu, 0, from)
}

/// Saves the state, with `from` to return to, and goes to the vector `kind` bytes into the four for where
/// the vCPU comes from.
pub(crate) fn enter(vcpu: &mut Vcpu, kind: u64, from: u64) -> u64 {
    let spsr = pstate(vcpu);
    let from_el1 = at_el1(vcpu);
    let group = match (from_el1, spsr & psr::SP != 0) {
        (true, false) => 0x000,
        (true, true) => 0x200,
        (false, _) => 0x400,
    };
    Place::Spsr.set(vcpu, spsr);
    Place::Elr.set(vcpu, from);
    go(vcpu, true, true);
    let control = Place::Sctlr.get(vcpu);
    let mut pstate = Place::Pstate.get(vcpu);
    pstate = pstate & !(psr::IL | psr::SS | psr::UAO | psr::SSBS) | psr::DAIF;
    if control & sctlr::DSSBS != 0 {
        pstate |= psr::SSBS;
    }
    Place::Pstate.set(vcpu, pstate);
    if control & sctlr::SPAN == 0 && !Absent::of(vcpu).pan {
        vcpu.private.pan = 1;
    }
    vcpu.cpu.pc = Place::Vbar.get(vcpu) + group + kind;
    vcpu.cpu.pc
}

/// PSTATE as an exception saves it in SPSR_EL1.
#[must_use]
pub fn pstate(vcpu: &Vcpu) -> u64 {
    let level = if at_el1(vcpu) { psr::EL1 } else { 0 };
    let nzcv = u64::from(to_arm(FlagsAt::Saved, vcpu.cpu.flags, 0));
    let pan = vcpu.private.pan * psr::PAN;
    (place::pstate(vcpu) | level | nzcv | pan) & !psr::DEBUGS
}

/// For a vCPU whose context has [`Ctx::SINGLE_STEP`] or [`Ctx::POINTS`], or had it until an exception: whether it is to do an instruction before the
/// exception that ends the step. `None`: steps are off where it is now. From here on the context says of both whether they are on.
pub fn to_step(vcpu: &mut Vcpu) -> Option<bool> {
    renew_debugging(vcpu).then(|| Place::Pstate.get(vcpu) & psr::SS != 0)
}

/// Says that such a vCPU has done the instruction.
pub fn has_stepped(vcpu: &mut Vcpu) {
    let pstate = Place::Pstate.get(vcpu);
    Place::Pstate.set(vcpu, pstate & !psr::SS);
}

/// Gives a vCPU that is as [`reset`] leaves it, but for its control registers, PSTATE as [`pstate`] tells it of another, and SP_EL0 and SP_EL1.
/// `None`: no vCPU can have it between two instructions, so far as is known here. Then nothing has changed.
pub fn set_state(vcpu: &mut Vcpu, state: u64, [sp_el0, sp_el1]: [u64; 2]) -> Option<()> {
    // Where IL is set, its exception comes before the next instruction.
    const KEPT: u64 = psr::RETURNED & !psr::IL | psr::SS;
    let (el1, own) = match state & psr::MODE {
        0b0_0000 => (false, false),
        0b0_0100 => (true, false),
        0b0_0101 => (true, true),
        _ => return None,
    };
    let absent = Absent::of(vcpu);
    let lacks = absent.pan && state & psr::PAN != 0 || absent.uao && state & psr::UAO != 0;
    if lacks || state & !(psr::MODE | psr::NZCV | psr::PAN | KEPT) != 0 {
        return None;
    }
    go(vcpu, el1, own);
    Place::SpEl0.set(vcpu, sp_el0);
    Place::SpEl1.set(vcpu, sp_el1);
    vcpu.cpu.sp = if el1 && own { sp_el1 } else { sp_el0 };
    set_pstate(vcpu, state & (KEPT | psr::SP));
    vcpu.private.pan = u64::from(state & psr::PAN != 0);
    vcpu.cpu.flags = Flags::from_arm((state & psr::NZCV) as u32);
    follow_debugger(vcpu);
    Some(())
}

/// Whether an `ERET` here goes to a state that this CPU has, so that [`eret`] doesn't ask for the fetch.
#[must_use]
pub fn returns(vcpu: &Vcpu) -> bool {
    let spsr = Place::Spsr.get(vcpu);
    at_el1(vcpu)
        && spsr & psr::IL == 0
        && matches!(spsr & psr::MODE, 0b0_0000 | 0b0_0100 | 0b0_0101)
}

/// `ERET`: gives the address to go on at, in the state that SPSR_EL1 says. It is in `cpu.pc` too.
///
/// If SPSR_EL1 asks for what this CPU doesn't have, that ends in an exception at the new address, and so
/// at its vector. So does an `ERET` at EL0. `fetch` tells whether there is an instruction at the address,
/// in the new state, or else gives the status for [`Trap::Fetch`]. Only an illegal return asks it: that
/// exception comes before the one for the illegal state.
pub fn eret(vcpu: &mut Vcpu, fetch: impl FnOnce(&Vcpu, u64) -> Result<(), u8>) -> u64 {
    const ERET: u32 = 0xd69f_03e0;
    if !at_el1(vcpu) {
        return raise(vcpu, Trap::Undefined(ERET));
    }
    let spsr = Place::Spsr.get(vcpu);
    let own = Place::Pstate.get(vcpu) & psr::SP != 0;
    // EL0; EL1 with the stack pointer of EL0, and with its own. Else the level and the stack
    // pointer stay.
    let (el1, own, illegal) = match spsr & psr::MODE {
        0b0_0000 => (false, false, false),
        0b0_0100 => (true, false, false),
        0b0_0101 => (true, true, false),
        _ => (true, own, true),
    };
    go(vcpu, el1, own);
    let absent = Absent::of(vcpu);
    let mut pstate = Place::Pstate.get(vcpu) & !psr::RETURNED | spsr & psr::RETURNED;
    if absent.uao {
        pstate &= !psr::UAO;
    }
    if illegal {
        pstate |= psr::IL;
    }
    set_pstate(vcpu, pstate);
    vcpu.private.pan = u64::from(spsr & psr::PAN != 0 && !absent.pan);
    vcpu.cpu.flags = Flags::from_arm((spsr & psr::NZCV) as u32);
    vcpu.cpu.excl_addr = Cpu::RESET.excl_addr;
    vcpu.cpu.pc = untagged(vcpu, Place::Elr.get(vcpu));
    let pc = vcpu.cpu.pc;
    if pstate & (psr::IL | psr::DEBUGS) == 0 {
        return pc;
    }
    if pstate & psr::DEBUGS != 0 {
        step(vcpu, spsr);
    }
    if pstate & psr::IL == 0 {
        pc
    } else if !pc.is_multiple_of(4) {
        raise(vcpu, Trap::MisalignedPc)
    } else if let Err(status) = fetch(vcpu, pc) {
        raise(vcpu, Trap::Fetch(status))
    } else {
        synchronous(vcpu, syndrome(class::ILLEGAL_STATE, 0), None, pc)
    }
}

/// The rest of an `ERET` while a debugger has something on. The context says still whether steps were on.
#[cold]
fn step(vcpu: &mut Vcpu, spsr: u64) {
    // Where they were on already, this was the instruction that was to be done.
    let was_on = vcpu.private.ctx.has(Ctx::SINGLE_STEP);
    let to_step = if was_on { 0 } else { spsr & psr::SS };
    let pstate = Place::Pstate.get(vcpu) & !psr::SS;
    Place::Pstate.set(vcpu, pstate | to_step);
    // Which clears it again where they are off.
    renew_debugging(vcpu);
    // Where there are breakpoints, each way there has to go through the runtime.
    vcpu.private.ready[0] = Ready::NOT;
}

/// An address to go to, without a tag where addresses of code can have one.
fn untagged(vcpu: &Vcpu, pc: u64) -> u64 {
    let high = pc >> 55 & 1;
    let half = high as usize;
    let control = Place::Tcr.get(vcpu);
    if control & tcr::TBI[half] == 0 || control & tcr::TBID[half] != 0 {
        pc
    } else if high != 0 {
        pc | 0xff << 56
    } else {
        pc & !(0xff << 56)
    }
}

/// The syndrome of a word that did not go through.
fn undefined(vcpu: &Vcpu, word: u32) -> u64 {
    let unknown = syndrome(class::UNKNOWN, 0);
    let inst = decode(word);
    if !Absent::of(vcpu).offers(inst.need()) {
        return unknown;
    }
    let refused = match inst {
        Inst::Mrs { reg, .. } => {
            // FEAT_IDST: programs that read an identification register are told so.
            let id = reg.op0() == 3 && matches!(reg.op1(), 0 | 1 | 3) && reg.crn() == 0;
            match check(vcpu, reg, false) {
                Err(_) if id && reg.crm() < 8 && !at_el1(vcpu) => Err(Why::Trapped),
                other => other,
            }
        }
        Inst::Msr { reg, .. } => check(vcpu, reg, true),
        Inst::MsrImm { field, .. } => check_field(vcpu, field),
        Inst::Sys { op, .. } => check_operation(vcpu, op),
        Inst::Hint { op, .. } => check_wait(vcpu, op),
        _ => {
            let vectors = inst.uses().v | inst.defs().v != 0;
            if vectors && vcpu.private.ctx.has(Ctx::FP_TRAPPED) {
                Err(Why::FpTrapped)
            } else {
                Ok(())
            }
        }
    };
    match (refused, inst) {
        (Err(Why::FpTrapped), _) => syndrome(class::FP, ALWAYS),
        (Err(Why::Trapped), Inst::Hint { op, .. }) => {
            let wfe = u64::from(op == HintOp::Wfe);
            syndrome(class::WAIT, ALWAYS | wfe)
        }
        (Err(Why::Trapped), _) => {
            let field = |at: u32, bits: u32| u64::from(word >> at & ((1 << bits) - 1));
            let iss = field(19, 2) << 20
                | field(5, 3) << 17
                | field(16, 3) << 14
                | field(12, 4) << 10
                | field(0, 5) << 5
                | field(8, 4) << 1
                | field(21, 1);
            syndrome(class::SYSTEM, iss)
        }
        _ => unknown,
    }
}

/// Whether this vCPU may do `word`, which is `DC`, `IC`, `TLBI` or `AT`, or `WFI` or `WFE`. If not, it
/// gets [`Trap::Undefined`]. An operation that is allowed may still be one that nobody knows.
#[must_use]
pub fn allows(vcpu: &Vcpu, word: u32) -> bool {
    match decode(word) {
        Inst::Sys { op, .. } => check_operation(vcpu, op).is_ok(),
        Inst::Hint { op, .. } => check_wait(vcpu, op).is_ok(),
        _ => true,
    }
}

fn check_operation(vcpu: &Vcpu, op: SysOp) -> Result<(), Why> {
    if at_el1(vcpu) {
        // AT S1E1RP and S1E1WP are of FEAT_PAN2.
        if Absent::of(vcpu).pan && (op.op1(), op.crn(), op.crm()) == (0, 7, 9) {
            return Err(Why::Missing);
        }
        // From 4 on they are of EL2 and EL3.
        return if op.op1() < 4 {
            Ok(())
        } else {
            Err(Why::Level)
        };
    }
    let bit = match (op.op1(), op.crn(), op.crm(), op.op2()) {
        // DC ZVA
        (3, 7, 4, 1) => sctlr::DZE,
        // IC IVAU, DC CVAC, CVAU, CVAP, CVADP, CIVAC
        (3, 7, 5 | 10..=14, 1) => sctlr::UCI,
        _ => return Err(Why::Level),
    };
    if Place::Sctlr.get(vcpu) & bit != 0 {
        Ok(())
    } else {
        Err(Why::Trapped)
    }
}

fn check_wait(vcpu: &Vcpu, op: HintOp) -> Result<(), Why> {
    let bit = match op {
        HintOp::Wfi => sctlr::NTWI,
        HintOp::Wfe => sctlr::NTWE,
        _ => return Ok(()),
    };
    if at_el1(vcpu) || Place::Sctlr.get(vcpu) & bit != 0 {
        Ok(())
    } else {
        Err(Why::Trapped)
    }
}

/// What an `AT` operation asks: the access, whether it is EL0's, and whether PAN keeps it out.
/// `None`: this CPU doesn't have it. [`set_par`] takes the answer.
#[must_use]
pub fn at(vcpu: &Vcpu, op: SysOp) -> Option<(Access, bool, bool)> {
    let pan = vcpu.private.pan != 0;
    Some(match (op.op1(), op.crn(), op.crm(), op.op2()) {
        (0, 7, 8, 0) => (Access::Read, false, false),
        (0, 7, 8, 1) => (Access::Write, false, false),
        (0, 7, 8, 2) => (Access::Read, true, false),
        (0, 7, 8, 3) => (Access::Write, true, false),
        (0, 7, 9, 0) => (Access::Read, false, pan),
        (0, 7, 9, 1) => (Access::Write, false, pan),
        _ => return None,
    })
}

/// PAR_EL1 after an `AT` of `va`, by the walk and the check of its rights.
pub fn set_par(vcpu: &mut Vcpu, va: u64, answer: Result<Leaf, Fault>) {
    const ALWAYS_SET: u64 = 1 << 11;
    const FAILED: u64 = 1 << 0;
    /// Of no meaning outside the secure world, and set in Apple's chips.
    const NOT_SECURE: u64 = 1 << 9;
    let value = match answer {
        Err(fault) => ALWAYS_SET | u64::from(fault.status()) << 1 | FAILED,
        Ok(leaf) => {
            // Device memory, and normal memory that is not cached at all, are always shared by all.
            let shareability = match leaf.allows.memory {
                0x00..=0x0f | 0x44 => 0b10,
                _ => leaf.allows.shareability,
            };
            u64::from(leaf.allows.memory) << 56
                | leaf.at(va) & 0x000f_ffff_ffff_f000
                | ALWAYS_SET
                | NOT_SECURE
                | u64::from(shareability) << 7
        }
    };
    Place::Par.set(vcpu, value);
}

/// The vCPU as it starts, at first and by PSCI's CPU_ON: at EL1 with its own stack pointer, everything
/// masked, the MMU off, `pc` and X0 as given, its CPU interface and its timers off. The counter's place in
/// `shown` stays. The vCPUs returned are to look at the interrupt controller.
pub fn reset(vcpu: &mut Vcpu, machine: &Machine<'_>, pc: u64, x0: u64) -> Kicks {
    vcpu.cpu = Cpu::RESET;
    vcpu.cpu.pc = pc;
    vcpu.cpu.x[0] = x0;
    vcpu.shown.tpidrro_el0 = 0;
    vcpu.private.tpidr_el1 = 0;
    vcpu.private.pan = 0;
    // The controller still has the timers' lines as they were when the vCPU went off.
    let lines = Place::TimerLines.get(vcpu);
    registers::reset(vcpu);
    Place::TimerLines.set(vcpu, lines);
    Place::Absent.set(vcpu, machine.identity.absent.word());
    vcpu.private.ctx = Ctx(0);
    go(vcpu, true, true);
    Place::Pstate.set(vcpu, psr::DAIF | psr::SP);
    let kicks = machine.gic.reset_interface(machine.number);
    let _ = timer::update(vcpu, machine);
    // Something may wait already.
    vcpu.private.pending = LOOK;
    kicked(vcpu, machine.number, kicks)
}
