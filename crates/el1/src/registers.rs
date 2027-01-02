//! The system registers: one table that says of each where it is kept and who may do what with it, and
//! the reads and writes that go by it.

use core::fmt;
use core::mem::offset_of;

use a64::{Inst, PstateField, SysReg, decode};
use gic::Kicks;
use state::{Flags, Private, Shown, Vcpu, to_arm};
use unit::{Ctx, FlagsAt};

use crate::access::Registers;
use crate::identity::Absent;
use crate::identity::{self, Identity};
use crate::interrupt::{LOOK, acknowledge, kicked};
use crate::place::{
    Place, at_el1, follow_debugger, go, mdscr, psr, pstate, sctlr, set_context, set_pstate,
};
use crate::points::control;
use crate::{Machine, timer};

/// What a write leaves for the caller to do. Each vCPU does its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Effect {
    /// Nothing: the unit goes on.
    Nothing,
    /// `cpu.sp`, FP's registers or `private.ctx` are others now: on at the next instruction, by a lookup.
    Reenter,
    /// The registers of [`paging`] have changed, and with them maybe the context. [`Effect::Reenter`]
    /// holds as well. ARM lets a kernel see this only after an `isb`, but it may be at once.
    Paging,
    /// The timers' next deadline, as a value of the counter; `None` if there is none.
    Deadline(Option<u64>),
    /// These other vCPUs are to look at the interrupt controller: [`LOOK`].
    Kicks(Kicks),
}

/// A register that this vCPU cannot read or write like this. The instruction is undefined or
/// trapped; [`crate::Trap::Undefined`] tells which.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused {
    pub register: SysReg,
    pub write: bool,
    pub why: Why,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// It is not in the table: of a feature we don't offer, or of a kind we don't know. This one is
    /// worth a line in the log.
    Missing,
    /// It can only be read, or only be written.
    Direction,
    /// Not from this level, or not with this stack pointer.
    Level,
    /// The kernel keeps it from programs, by a bit of a control register.
    Trapped,
    /// Floating point is off.
    FpTrapped,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Refused {
            register,
            write,
            why,
        } = *self;
        let access = if write { "write to" } else { "read of" };
        let number = |f: &mut fmt::Formatter<'_>, r: SysReg| {
            let (op0, op1, crn, crm, op2) = (r.op0(), r.op1(), r.crn(), r.crm(), r.op2());
            write!(f, "S{op0}_{op1}_c{crn}_c{crm}_{op2}")
        };
        write!(f, "a {access} ")?;
        match register.name(write) {
            Some(name) => f.write_str(name)?,
            None => number(f, register)?,
        }
        f.write_str(match why {
            Why::Missing => ", which this CPU doesn't have",
            Why::Direction => ", which allows the other direction only",
            Why::Level => ", which is not for this level",
            Why::Trapped => ", which the kernel traps",
            Why::FpTrapped => " while floating point is off",
        })
    }
}

impl core::error::Error for Refused {}

/// Where a register's value is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kept {
    /// A word of its own.
    Word(Place),
    /// A field of [`Vcpu`], this many bytes from its start: see [`field`].
    Field(Field),
    /// Always the same. Writes change nothing.
    Fixed(u64),
    /// [`Identity`] has it.
    Identity,
    /// The interrupt controller has it.
    Gic,
    /// [`made`] and [`change`] know what to do.
    Made,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    TpidrEl0,
    TpidrroEl0,
    TpidrEl1,
}

/// Which programs may use a register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum El0 {
    Never,
    /// Read alone, or as EL1 may.
    Reads,
    Always,
    /// Where this bit of SCTLR_EL1 is set; else it is trapped.
    Sctlr(u64),
    /// The same with CNTKCTL_EL1, and any of these bits.
    Cntkctl(u64),
    /// Where this bit of MDSCR_EL1 is clear.
    Mdscr(u64),
}

/// What a write that changes the value leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum After {
    Nothing,
    Context,
    /// If one of these bits changes.
    Paging(u64),
    /// The same.
    Debugger(u64),
    Timers,
}

struct Row {
    register: SysReg,
    kept: Kept,
    read: bool,
    write: bool,
    el0: El0,
    reset: u64,
    /// The bits that keep what is written. The others are of features this CPU doesn't have.
    writable: u64,
    /// Those of the others that read as one.
    ones: u64,
    /// The bits that are kept and ask for something nobody does.
    idle: u64,
    after: After,
}

impl Row {
    const fn new(register: SysReg, kept: Kept) -> Row {
        Row {
            register,
            kept,
            read: true,
            write: true,
            el0: El0::Never,
            reset: 0,
            writable: u64::MAX,
            ones: 0,
            idle: 0,
            after: After::Nothing,
        }
    }

    const fn read_only(mut self) -> Row {
        self.write = false;
        self
    }

    const fn write_only(mut self) -> Row {
        self.read = false;
        self
    }

    const fn el0(mut self, el0: El0) -> Row {
        self.el0 = el0;
        self
    }

    const fn reset(mut self, value: u64) -> Row {
        self.reset = value;
        self
    }

    const fn ones(mut self, bits: u64) -> Row {
        self.ones = bits;
        self
    }

    const fn idle(mut self, bits: u64) -> Row {
        self.idle = bits;
        self
    }

    const fn after(mut self, after: After) -> Row {
        self.after = after;
        self
    }
}

const fn word(register: SysReg, place: Place, writable: u64) -> Row {
    let mut row = Row::new(register, Kept::Word(place));
    row.writable = writable;
    row
}

const fn field(register: SysReg, field: Field) -> Row {
    Row::new(register, Kept::Field(field))
}

/// A register that has no use here but that kernels write: what they write is dropped.
const fn fixed(register: SysReg, value: u64) -> Row {
    let mut row = Row::new(register, Kept::Fixed(value));
    row.writable = 0;
    row
}

const fn identity(register: SysReg) -> Row {
    Row::new(register, Kept::Identity).read_only()
}

const fn gic(register: SysReg) -> Row {
    Row::new(register, Kept::Gic)
}

const fn made(register: SysReg) -> Row {
    Row::new(register, Kept::Made)
}

const TCR_WRITABLE: u64 = ones(0, 5) // T0SZ
    | ones(7, 34) // EPD0, IRGN0 to TG0, T1SZ, A1, EPD1, IRGN1 to TG1, IPS
    | ones(36, 38) // AS, TBI0, TBI1
    | ones(41, 42) // HPD0, HPD1
    | ones(51, 52) // TBID0, TBID1
    | ones(55, 56); // E0PD0, E0PD1

/// The bits `from` to `to`, both included.
const fn ones(from: u32, to: u32) -> u64 {
    (u64::MAX >> (63 - to)) & (u64::MAX << from)
}

const FPSR_WRITABLE: u64 = 1 << 27 | 1 << 7 | 0x1f;

const EL0PCTEN: u64 = 1 << 0;
const EL0VCTEN: u64 = 1 << 1;
const EL0VTEN: u64 = 1 << 8;
const EL0PTEN: u64 = 1 << 9;

/// S3_6_C15_C8_3, which is Apple's own. The kernel of macOS reads and writes it for each thread of an Intel program as it goes from one to
/// another, and doesn't ask whether it is there. By measurement it holds two of Intel's flags, PF and AF, which ARM has no place for. Here it
/// keeps what is written, all 64 bits of it, and nothing else reads or changes it: no instruction sets the two flags yet.
pub const INTEL_FLAGS: SysReg = SysReg::new(3, 6, 15, 8, 3);

/// What follows a write that turns a breakpoint or a watchpoint on or off. What it is for besides is looked at as a vCPU comes to EL0.
const POINT: After = After::Debugger(control::ON | control::EL0);

/// Sorted by encoding. The range that Arm keeps for identification is not in it: [`Identity::read`].
static ROWS: &[Row] = &[
    word(SysReg::DBGBVR0_EL1, Place::Dbgbvr0, !3),
    word(SysReg::DBGBCR0_EL1, Place::Dbgbcr0, 0x00ff_e1e7)
        .idle(control::EL1 | control::BREAKPOINT_TYPE)
        .after(POINT),
    word(SysReg::DBGWVR0_EL1, Place::Dbgwvr0, !3),
    word(SysReg::DBGWCR0_EL1, Place::Dbgwcr0, 0x1f1f_ffff)
        .idle(control::EL1 | control::IS_LINKED)
        .after(POINT),
    word(SysReg::DBGBVR1_EL1, Place::Dbgbvr1, !3),
    word(SysReg::DBGBCR1_EL1, Place::Dbgbcr1, 0x00ff_e1e7)
        .idle(control::EL1 | control::BREAKPOINT_TYPE)
        .after(POINT),
    word(SysReg::DBGWVR1_EL1, Place::Dbgwvr1, !3),
    word(SysReg::DBGWCR1_EL1, Place::Dbgwcr1, 0x1f1f_ffff)
        .idle(control::EL1 | control::IS_LINKED)
        .after(POINT),
    word(SysReg::MDCCINT_EL1, Place::Mdccint, 3 << 29),
    word(
        SysReg::MDSCR_EL1,
        Place::Mdscr,
        mdscr::SS | mdscr::TDCC | mdscr::KDE | mdscr::MDE,
    )
    .after(After::Debugger(mdscr::SS | mdscr::KDE | mdscr::MDE)),
    word(SysReg::DBGBVR2_EL1, Place::Dbgbvr2, !3),
    word(SysReg::DBGBCR2_EL1, Place::Dbgbcr2, 0x00ff_e1e7)
        .idle(control::EL1 | control::BREAKPOINT_TYPE)
        .after(POINT),
    word(SysReg::DBGWVR2_EL1, Place::Dbgwvr2, !3),
    word(SysReg::DBGWCR2_EL1, Place::Dbgwcr2, 0x1f1f_ffff)
        .idle(control::EL1 | control::IS_LINKED)
        .after(POINT),
    word(SysReg::DBGBVR3_EL1, Place::Dbgbvr3, !3),
    word(SysReg::DBGBCR3_EL1, Place::Dbgbcr3, 0x00ff_e1e7)
        .idle(control::EL1 | control::BREAKPOINT_TYPE)
        .after(POINT),
    word(SysReg::DBGWVR3_EL1, Place::Dbgwvr3, !3),
    word(SysReg::DBGWCR3_EL1, Place::Dbgwcr3, 0x1f1f_ffff)
        .idle(control::EL1 | control::IS_LINKED)
        .after(POINT),
    word(SysReg::DBGBVR4_EL1, Place::Dbgbvr4, !3),
    word(SysReg::DBGBCR4_EL1, Place::Dbgbcr4, 0x00ff_e1e7)
        .idle(control::EL1 | control::BREAKPOINT_TYPE)
        .after(POINT),
    word(SysReg::DBGBVR5_EL1, Place::Dbgbvr5, !3),
    word(SysReg::DBGBCR5_EL1, Place::Dbgbcr5, 0x00ff_e1e7)
        .idle(control::EL1 | control::BREAKPOINT_TYPE)
        .after(POINT),
    fixed(SysReg::MDRAR_EL1, 0).read_only(),
    made(SysReg::OSLAR_EL1).write_only(),
    made(SysReg::OSLSR_EL1).read_only(),
    // Of the OS double lock, which this CPU doesn't have.
    fixed(SysReg::OSDLR_EL1, 0),
    // The debugger's channel: nobody is at its other end, so it is empty and never full.
    fixed(SysReg::MDCCSR_EL0, 0)
        .read_only()
        .el0(El0::Mdscr(mdscr::TDCC)),
    fixed(SysReg::DBGDTR_EL0, 0).el0(El0::Mdscr(mdscr::TDCC)),
    fixed(SysReg::DBGDTRRX_EL0, 0).el0(El0::Mdscr(mdscr::TDCC)),
    identity(SysReg::MIDR_EL1),
    identity(SysReg::MPIDR_EL1),
    identity(SysReg::REVIDR_EL1),
    word(SysReg::SCTLR_EL1, Place::Sctlr, sctlr::WRITABLE)
        .ones(sctlr::ONES)
        .reset(sctlr::ONES | sctlr::SPAN)
        .idle(sctlr::A)
        .after(After::Paging(sctlr::M | sctlr::WXN)),
    fixed(SysReg::ACTLR_EL1, 0),
    word(SysReg::CPACR_EL1, Place::Cpacr, 3 << 20).after(After::Context),
    word(SysReg::TTBR0_EL1, Place::Ttbr0, !1).after(After::Paging(u64::MAX)),
    word(SysReg::TTBR1_EL1, Place::Ttbr1, !1).after(After::Paging(u64::MAX)),
    word(SysReg::TCR_EL1, Place::Tcr, TCR_WRITABLE).after(After::Paging(u64::MAX)),
    word(SysReg::APIAKEYLO_EL1, Place::ApiaKeyLo, u64::MAX),
    word(SysReg::APIAKEYHI_EL1, Place::ApiaKeyHi, u64::MAX),
    word(SysReg::APIBKEYLO_EL1, Place::ApibKeyLo, u64::MAX),
    word(SysReg::APIBKEYHI_EL1, Place::ApibKeyHi, u64::MAX),
    word(SysReg::APDAKEYLO_EL1, Place::ApdaKeyLo, u64::MAX),
    word(SysReg::APDAKEYHI_EL1, Place::ApdaKeyHi, u64::MAX),
    word(SysReg::APDBKEYLO_EL1, Place::ApdbKeyLo, u64::MAX),
    word(SysReg::APDBKEYHI_EL1, Place::ApdbKeyHi, u64::MAX),
    word(SysReg::APGAKEYLO_EL1, Place::ApgaKeyLo, u64::MAX),
    word(SysReg::APGAKEYHI_EL1, Place::ApgaKeyHi, u64::MAX),
    word(SysReg::SPSR_EL1, Place::Spsr, 0xffff_ffff),
    word(SysReg::ELR_EL1, Place::Elr, u64::MAX),
    made(SysReg::SP_EL0),
    made(SysReg::SPSEL),
    made(SysReg::CURRENTEL).read_only(),
    made(SysReg::PAN),
    made(SysReg::UAO),
    gic(SysReg::ICC_PMR_EL1),
    fixed(SysReg::AFSR0_EL1, 0),
    fixed(SysReg::AFSR1_EL1, 0),
    word(SysReg::ESR_EL1, Place::Esr, ones(0, 55)),
    word(SysReg::FAR_EL1, Place::Far, u64::MAX),
    word(SysReg::PAR_EL1, Place::Par, u64::MAX),
    word(SysReg::MAIR_EL1, Place::Mair, u64::MAX).after(After::Paging(u64::MAX)),
    fixed(SysReg::AMAIR_EL1, 0),
    word(SysReg::VBAR_EL1, Place::Vbar, !0x7ff),
    made(SysReg::ISR_EL1).read_only(),
    gic(SysReg::ICC_IAR0_EL1).read_only(),
    gic(SysReg::ICC_EOIR0_EL1).write_only(),
    gic(SysReg::ICC_HPPIR0_EL1).read_only(),
    gic(SysReg::ICC_BPR0_EL1),
    gic(SysReg::ICC_AP0R0_EL1),
    gic(SysReg::ICC_AP1R0_EL1),
    gic(SysReg::ICC_DIR_EL1).write_only(),
    gic(SysReg::ICC_RPR_EL1).read_only(),
    gic(SysReg::ICC_SGI1R_EL1).write_only(),
    gic(SysReg::ICC_ASGI1R_EL1).write_only(),
    gic(SysReg::ICC_SGI0R_EL1).write_only(),
    gic(SysReg::ICC_IAR1_EL1).read_only(),
    gic(SysReg::ICC_EOIR1_EL1).write_only(),
    gic(SysReg::ICC_HPPIR1_EL1).read_only(),
    gic(SysReg::ICC_BPR1_EL1),
    gic(SysReg::ICC_CTLR_EL1),
    gic(SysReg::ICC_SRE_EL1),
    gic(SysReg::ICC_IGRPEN0_EL1),
    gic(SysReg::ICC_IGRPEN1_EL1),
    word(SysReg::CONTEXTIDR_EL1, Place::Contextidr, 0xffff_ffff),
    field(SysReg::TPIDR_EL1, Field::TpidrEl1),
    // Who may use the counters and the timers, and the events for `wfe`, which ends by itself.
    word(SysReg::CNTKCTL_EL1, Place::Cntkctl, 0x3ff),
    made(SysReg::CCSIDR_EL1).read_only(),
    identity(SysReg::CLIDR_EL1),
    identity(SysReg::AIDR_EL1),
    word(SysReg::CSSELR_EL1, Place::Csselr, 0xf),
    identity(SysReg::CTR_EL0).el0(El0::Sctlr(sctlr::UCT)),
    made(SysReg::DCZID_EL0).read_only().el0(El0::Always),
    made(SysReg::NZCV).el0(El0::Always),
    made(SysReg::DAIF).el0(El0::Sctlr(sctlr::UMA)),
    made(SysReg::DIT).el0(El0::Always),
    made(SysReg::SSBS).el0(El0::Always),
    made(SysReg::FPCR).el0(El0::Always),
    made(SysReg::FPSR).el0(El0::Always),
    field(SysReg::TPIDR_EL0, Field::TpidrEl0).el0(El0::Always),
    field(SysReg::TPIDRRO_EL0, Field::TpidrroEl0).el0(El0::Reads),
    identity(SysReg::CNTFRQ_EL0).el0(El0::Cntkctl(EL0PCTEN | EL0VCTEN)),
    made(SysReg::CNTPCT_EL0)
        .read_only()
        .el0(El0::Cntkctl(EL0PCTEN)),
    made(SysReg::CNTVCT_EL0)
        .read_only()
        .el0(El0::Cntkctl(EL0VCTEN)),
    made(SysReg::CNTP_TVAL_EL0).el0(El0::Cntkctl(EL0PTEN)),
    made(SysReg::CNTP_CTL_EL0).el0(El0::Cntkctl(EL0PTEN)),
    word(SysReg::CNTP_CVAL_EL0, Place::CntpCval, u64::MAX)
        .el0(El0::Cntkctl(EL0PTEN))
        .after(After::Timers),
    made(SysReg::CNTV_TVAL_EL0).el0(El0::Cntkctl(EL0VTEN)),
    made(SysReg::CNTV_CTL_EL0).el0(El0::Cntkctl(EL0VTEN)),
    word(SysReg::CNTV_CVAL_EL0, Place::CntvCval, u64::MAX)
        .el0(El0::Cntkctl(EL0VTEN))
        .after(After::Timers),
    word(INTEL_FLAGS, Place::IntelFlags, u64::MAX),
];

/// The rest of the range that Arm keeps for identification.
static RANGE: Row = identity(SysReg::new(3, 0, 0, 1, 0));

fn find(register: SysReg) -> Option<&'static Row> {
    if let Ok(at) = ROWS.binary_search_by_key(&register.0, |row| row.register.0) {
        return Some(&ROWS[at]);
    }
    (register.0 & !0x3f == SysReg::new(3, 0, 0, 0, 0).0 && register.crm() != 0).then_some(&RANGE)
}

/// Whether the vCPU may do this, and with what.
pub(crate) fn check(vcpu: &Vcpu, register: SysReg, write: bool) -> Result<(), Why> {
    checked(vcpu, register, write).map(drop)
}

fn checked(vcpu: &Vcpu, register: SysReg, write: bool) -> Result<&'static Row, Why> {
    let row = find(register).ok_or(Why::Missing)?;
    let absent = Absent::of(vcpu);
    if absent.pan && register == SysReg::PAN || absent.uao && register == SysReg::UAO {
        return Err(Why::Missing);
    }
    if !(if write { row.write } else { row.read }) {
        return Err(Why::Direction);
    }
    if at_el1(vcpu) {
        // A stack pointer in use has no other name.
        let own = Place::Pstate.get(vcpu) & psr::SP != 0;
        if register == SysReg::SP_EL0 && !own {
            return Err(Why::Level);
        }
    } else {
        let open = match row.el0 {
            El0::Never => return Err(Why::Level),
            El0::Reads if write => return Err(Why::Level),
            El0::Reads | El0::Always => true,
            El0::Sctlr(bit) => Place::Sctlr.get(vcpu) & bit != 0,
            El0::Cntkctl(bits) => Place::Cntkctl.get(vcpu) & bits != 0,
            El0::Mdscr(bit) => Place::Mdscr.get(vcpu) & bit == 0,
        };
        if !open {
            return Err(Why::Trapped);
        }
    }
    if matches!(register, SysReg::FPCR | SysReg::FPSR) && vcpu.private.ctx.has(Ctx::FP_TRAPPED) {
        return Err(Why::FpTrapped);
    }
    Ok(row)
}

/// `MRS`. Reading an interrupt's number (`ICC_IAR1_EL1`) acknowledges it.
///
/// # Errors
/// The vCPU gets an exception instead: [`crate::Trap::Undefined`] with the word.
pub fn read(vcpu: &mut Vcpu, machine: &Machine<'_>, register: SysReg) -> Result<u64, Refused> {
    let refused = |why| Refused {
        register,
        write: false,
        why,
    };
    let row = checked(vcpu, register, false).map_err(refused)?;
    let missing = refused(Why::Missing);
    Ok(match row.kept {
        Kept::Word(place) => place.get(vcpu),
        Kept::Field(field) => *place(vcpu, field),
        Kept::Fixed(value) => value,
        Kept::Identity => machine
            .identity
            .read(register, machine.number)
            .ok_or(missing)?,
        Kept::Gic if register == SysReg::ICC_IAR0_EL1 => {
            acknowledge(vcpu, machine.gic, machine.number, 0)
        }
        Kept::Gic if register == SysReg::ICC_IAR1_EL1 => {
            acknowledge(vcpu, machine.gic, machine.number, 1)
        }
        Kept::Gic => machine
            .gic
            .read_register(machine.number, register.0)
            .map_err(|_| missing)?,
        Kept::Made => made_value(vcpu, machine, register).ok_or(missing)?,
    })
}

/// `MSR`, of a register or of an immediate: a number whose op0 is 0 is `MSR DAIFSet, #2` or one of
/// its like, bits 20 to 5 of the word as for the others, and has its value in itself.
///
/// # Errors
/// The vCPU gets an exception instead: [`crate::Trap::Undefined`] with the word.
pub fn write(
    vcpu: &mut Vcpu,
    machine: &Machine<'_>,
    register: SysReg,
    value: u64,
) -> Result<Effect, Refused> {
    let refused = |why| Refused {
        register,
        write: true,
        why,
    };
    if register.op0() == 0 {
        let (field, imm) = immediate(register).ok_or(refused(Why::Missing))?;
        return change_field(vcpu, field, imm).map_err(refused);
    }
    let row = checked(vcpu, register, true).map_err(refused)?;
    let missing = refused(Why::Missing);
    let changed = match row.kept {
        Kept::Word(place) => {
            let new = value & row.writable | row.ones;
            let changed = place.get(vcpu) ^ new;
            place.set(vcpu, new);
            changed
        }
        Kept::Field(field) => {
            *place(vcpu, field) = value;
            0
        }
        Kept::Fixed(_) => 0,
        Kept::Gic => {
            let kicks = machine
                .gic
                .write_register(machine.number, register.0, value)
                .map_err(|_| missing)?;
            let others = kicked(vcpu, machine.number, kicks);
            return Ok(if others == Kicks::NONE {
                Effect::Nothing
            } else {
                Effect::Kicks(others)
            });
        }
        Kept::Made => return change(vcpu, machine, register, value).ok_or(missing),
        Kept::Identity => return Err(missing),
    };
    if changed == 0 {
        return Ok(Effect::Nothing);
    }
    Ok(match row.after {
        After::Paging(bits) if changed & bits != 0 => {
            let el1 = at_el1(vcpu);
            set_context(vcpu, el1);
            Effect::Paging
        }
        After::Debugger(bits) if changed & bits != 0 => {
            follow_debugger(vcpu);
            Effect::Reenter
        }
        After::Nothing | After::Paging(_) | After::Debugger(_) => Effect::Nothing,
        After::Context => {
            let el1 = at_el1(vcpu);
            set_context(vcpu, el1);
            Effect::Reenter
        }
        After::Timers => Effect::Deadline(timer::update(vcpu, machine)),
    })
}

/// The bits of `value` that a write to `register` cannot give what they ask for: they belong to a
/// feature that this CPU doesn't have, or are kept and nobody does what they say. Worth a line in the
/// log, once for each register.
#[must_use]
pub fn unmet(register: SysReg, value: u64) -> u64 {
    let Some(row) = find(register) else {
        return 0;
    };
    match row.kept {
        Kept::Word(_) => value & !(row.writable | row.ones) | row.ones & !value | value & row.idle,
        Kept::Fixed(fixed) if !matches!(register, SysReg::DBGDTRTX_EL0 | SysReg::DBGDTR_EL0) => {
            value ^ fixed
        }
        // Nobody has LDTR and STTR access as EL1.
        Kept::Made if register == SysReg::UAO => value & psr::UAO,
        _ => 0,
    }
}

/// A register that translated code may use by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plain {
    /// Where in [`Vcpu`] its word is, in bytes from the start.
    pub offset: usize,
    /// The bits that keep what is written.
    pub writable: u64,
    /// Those of the others that are always 1. The rest is 0.
    pub ones: u64,
    /// Only [`write()`] knows what else a write does that changes one of these bits.
    pub asks: u64,
}

/// `None`: only [`read`] and [`write()`] know. It is for EL1's code alone, as programs may not use most of
/// these, and have no address for them.
#[must_use]
pub fn plain(register: SysReg) -> Option<Plain> {
    let row = find(register).filter(|row| row.read)?;
    let private = offset_of!(Vcpu, private);
    let offset = match row.kept {
        Kept::Word(place) => private + offset_of!(Private, regs) + place as usize * 8,
        Kept::Field(Field::TpidrEl0) => offset_of!(Vcpu, cpu) + offset_of!(state::Cpu, tpidr_el0),
        Kept::Field(Field::TpidrroEl0) => offset_of!(Vcpu, shown) + offset_of!(Shown, tpidrro_el0),
        Kept::Field(Field::TpidrEl1) => private + offset_of!(Private, tpidr_el1),
        _ => return None,
    };
    let asks = match row.after {
        _ if !row.write => u64::MAX,
        After::Nothing => row.idle,
        After::Paging(bits) | After::Debugger(bits) => bits | row.idle,
        After::Context | After::Timers => u64::MAX,
    };
    Some(Plain {
        offset,
        writable: row.writable,
        ones: row.ones,
        asks,
    })
}

/// The registers that say how addresses are translated.
#[must_use]
pub fn paging(vcpu: &Vcpu, identity: &Identity) -> Registers {
    Registers {
        sctlr: Place::Sctlr.get(vcpu),
        tcr: Place::Tcr.get(vcpu),
        ttbr0: Place::Ttbr0.get(vcpu),
        ttbr1: Place::Ttbr1.get(vcpu),
        mair: Place::Mair.get(vcpu),
        pa_bits: identity.told_bits(),
        wide: false,
    }
}

/// All registers as a reset leaves them.
pub(crate) fn reset(vcpu: &mut Vcpu) {
    vcpu.private.regs.fill(0);
    for row in ROWS {
        if let Kept::Word(place) = row.kept {
            place.set(vcpu, row.reset);
        }
    }
    Place::OsLock.set(vcpu, 1);
    timer::allow(vcpu, None);
}

fn place(vcpu: &mut Vcpu, field: Field) -> &mut u64 {
    match field {
        Field::TpidrEl0 => &mut vcpu.cpu.tpidr_el0,
        Field::TpidrroEl0 => &mut vcpu.shown.tpidrro_el0,
        Field::TpidrEl1 => &mut vcpu.private.tpidr_el1,
    }
}

/// A register that is part of another place, or computed.
fn made_value(vcpu: &mut Vcpu, machine: &Machine<'_>, register: SysReg) -> Option<u64> {
    let pstate = pstate(vcpu);
    Some(match register {
        SysReg::NZCV => to_arm(FlagsAt::Saved, vcpu.cpu.flags, 0).into(),
        SysReg::DAIF => pstate & psr::DAIF,
        SysReg::DIT => pstate & psr::DIT,
        SysReg::SSBS => pstate & psr::SSBS,
        SysReg::UAO => pstate & psr::UAO,
        SysReg::SPSEL => pstate & psr::SP,
        SysReg::PAN => vcpu.private.pan * psr::PAN,
        SysReg::CURRENTEL => psr::EL1,
        SysReg::SP_EL0 => Place::SpEl0.get(vcpu),
        SysReg::FPCR => vcpu.cpu.fpcr.into(),
        SysReg::FPSR => vcpu.cpu.fpsr().into(),
        // OSLM: the lock is there.
        SysReg::OSLSR_EL1 => 1 << 3 | Place::OsLock.get(vcpu) << 1,
        SysReg::CCSIDR_EL1 => identity::cache(Place::Csselr.get(vcpu)).unwrap_or(0),
        // The size, and whether zeroing them is forbidden here.
        SysReg::DCZID_EL0 => {
            let forbidden = !at_el1(vcpu) && Place::Sctlr.get(vcpu) & sctlr::DZE == 0;
            identity::ZEROED | u64::from(forbidden) << 4
        }
        SysReg::ISR_EL1 => match machine.gic.signal(machine.number) {
            None => 0,
            Some(signal) => {
                // Told once, the controller tells no more until it is asked again.
                vcpu.private.pending |= LOOK;
                match signal {
                    gic::Signal::Irq => psr::I,
                    gic::Signal::Fiq => psr::F,
                    gic::Signal::Wake => 0,
                }
            }
        },
        SysReg::CNTPCT_EL0 | SysReg::CNTVCT_EL0 => machine.now,
        _ => return timer::read(vcpu, register, machine.now),
    })
}

fn change(vcpu: &mut Vcpu, machine: &Machine<'_>, register: SysReg, value: u64) -> Option<Effect> {
    let set_bits = |vcpu: &mut Vcpu, bits: u64| {
        let pstate = pstate(vcpu);
        set_pstate(vcpu, pstate & !bits | value & bits);
    };
    match register {
        SysReg::NZCV => {
            vcpu.cpu.flags = Flags::from_arm((value & psr::NZCV) as u32);
            return Some(Effect::Reenter);
        }
        SysReg::DAIF => set_bits(vcpu, psr::DAIF),
        SysReg::DIT => set_bits(vcpu, psr::DIT),
        SysReg::SSBS => set_bits(vcpu, psr::SSBS),
        SysReg::UAO => set_bits(vcpu, psr::UAO),
        SysReg::PAN => vcpu.private.pan = u64::from(value & psr::PAN != 0),
        SysReg::SPSEL => return Some(select_stack(vcpu, value & psr::SP != 0)),
        SysReg::SP_EL0 => Place::SpEl0.set(vcpu, value),
        SysReg::FPCR => {
            vcpu.cpu.set_fpcr(value as u32);
            return Some(Effect::Reenter);
        }
        SysReg::FPSR => {
            vcpu.cpu.set_fpsr((value & FPSR_WRITABLE) as u32);
            return Some(Effect::Reenter);
        }
        SysReg::OSLAR_EL1 => {
            Place::OsLock.set(vcpu, value & 1);
            follow_debugger(vcpu);
            return Some(Effect::Reenter);
        }
        _ => {
            timer::write(vcpu, register, value, machine.now)?;
            return Some(Effect::Deadline(timer::update(vcpu, machine)));
        }
    }
    Some(Effect::Nothing)
}

fn select_stack(vcpu: &mut Vcpu, own: bool) -> Effect {
    let before = Place::Pstate.get(vcpu) & psr::SP != 0;
    if own == before {
        return Effect::Nothing;
    }
    go(vcpu, true, own);
    Effect::Reenter
}

/// The field and the value of `MSR DAIFSet, #2` and its like, by bits 20 to 5 of the word.
fn immediate(number: SysReg) -> Option<(PstateField, u8)> {
    match decode(0xd500_001f | u32::from(number.0) << 5) {
        Inst::MsrImm { field, imm } => Some((field, imm)),
        _ => None,
    }
}

/// Whether the vCPU may write a field of PSTATE by an immediate.
pub(crate) fn check_field(vcpu: &Vcpu, field: PstateField) -> Result<(), Why> {
    let absent = Absent::of(vcpu);
    match field {
        PstateField::Tco | PstateField::AllInt => Err(Why::Missing),
        PstateField::Pan if absent.pan => Err(Why::Missing),
        PstateField::Uao if absent.uao => Err(Why::Missing),
        _ if at_el1(vcpu) => Ok(()),
        PstateField::Uao | PstateField::Pan | PstateField::SpSel => Err(Why::Level),
        PstateField::Ssbs | PstateField::Dit => Ok(()),
        PstateField::DaifSet | PstateField::DaifClr => {
            if Place::Sctlr.get(vcpu) & sctlr::UMA != 0 {
                Ok(())
            } else {
                Err(Why::Trapped)
            }
        }
    }
}

fn change_field(vcpu: &mut Vcpu, field: PstateField, imm: u8) -> Result<Effect, Why> {
    check_field(vcpu, field)?;
    let pstate = pstate(vcpu);
    let imm = u64::from(imm);
    let bit = |bit| {
        if imm & 1 != 0 {
            pstate | bit
        } else {
            pstate & !bit
        }
    };
    let new = match field {
        PstateField::DaifSet => pstate | imm << 6,
        PstateField::DaifClr => pstate & !(imm << 6),
        PstateField::Dit => bit(psr::DIT),
        PstateField::Ssbs => bit(psr::SSBS),
        PstateField::Uao => bit(psr::UAO),
        PstateField::Pan => {
            vcpu.private.pan = imm & 1;
            pstate
        }
        PstateField::SpSel => return Ok(select_stack(vcpu, imm & 1 != 0)),
        PstateField::Tco | PstateField::AllInt => return Err(Why::Missing),
    };
    set_pstate(vcpu, new);
    Ok(Effect::Nothing)
}
