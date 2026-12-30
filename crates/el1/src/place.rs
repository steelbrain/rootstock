//! Where `Private.regs` holds what, and the bits of PSTATE and of the control registers.

use core::mem::offset_of;

use state::{Cpu, HOST_REGS, Private, Vcpu};
use unit::Ctx;

/// A word of [`state::Private::regs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Place {
    /// SPSel, DAIF, SSBS, IL, UAO and DIT, where SPSR_EL1 has them, and zeros. At EL0 DIT is in [`state::Cpu`],
    /// where units of that level reach it, and nothing here.
    Pstate,
    /// SP_EL0 while another stack pointer is in use; else it means nothing. The same for the next.
    SpEl0,
    SpEl1,
    Sctlr,
    Tcr,
    Ttbr0,
    Ttbr1,
    Mair,
    Cpacr,
    Vbar,
    Esr,
    Far,
    Elr,
    Spsr,
    Par,
    Contextidr,
    Csselr,
    Cntkctl,
    CntvCtl,
    CntvCval,
    CntpCtl,
    CntpCval,
    /// The timers' lines as the interrupt controller was last told them, a bit each.
    TimerLines,
    /// The virtual timer's deadline is only a word while it moves to this count or a later one: see
    /// [`crate::timer::allow`].
    TimerFrom,
    ApiaKeyLo,
    ApiaKeyHi,
    ApibKeyLo,
    ApibKeyHi,
    ApdaKeyLo,
    ApdaKeyHi,
    ApdbKeyLo,
    ApdbKeyHi,
    ApgaKeyLo,
    ApgaKeyHi,
    Mdscr,
    Mdccint,
    /// Of the features that the machine leaves out: [`crate::identity::Absent`].
    Absent,
    /// OSLSR_EL1.OSLK.
    OsLock,
    Dbgbvr0,
    Dbgbcr0,
    Dbgbvr1,
    Dbgbcr1,
    Dbgwvr0,
    Dbgwcr0,
    Dbgwvr1,
    Dbgwcr1,
    /// [`crate::INTEL_FLAGS`].
    IntelFlags,
    Actlr,
}

const _: () = {
    let count = Place::Actlr as usize + 1;
    assert!(count <= HOST_REGS);
    // Units use many of them, and must find them away from all places in `Cpu` that kernels use as often.
    let regs = offset_of!(Private, regs) % Vcpu::SAME;
    assert!(regs >= offset_of!(Cpu, v) + 8 * 16 && regs + 8 * count <= offset_of!(Cpu, scratch));
    // `Cpu::work` meets those for debuggers alone, and what only Intel programs have.
    let work = offset_of!(Cpu, work) % Vcpu::SAME;
    assert!(work >= regs + 8 * Place::Dbgbvr0 as usize);
};

impl Place {
    /// What the vCPU has there.
    #[must_use]
    pub fn get(self, vcpu: &Vcpu) -> u64 {
        vcpu.private.regs[self as usize]
    }

    pub(crate) fn set(self, vcpu: &mut Vcpu, value: u64) {
        vcpu.private.regs[self as usize] = value;
    }
}

/// The bits of SPSR_EL1, and of [`Place::Pstate`].
pub(crate) mod psr {
    /// M\[4:0\]: the level and its stack pointer.
    pub(crate) const MODE: u64 = 0x1f;
    pub(crate) const EL1: u64 = 1 << 2;
    /// SPSel: the level's own stack pointer.
    pub(crate) const SP: u64 = 1 << 0;
    pub(crate) const F: u64 = 1 << 6;
    pub(crate) const I: u64 = 1 << 7;
    pub(crate) const A: u64 = 1 << 8;
    pub(crate) const D: u64 = 1 << 9;
    pub(crate) const DAIF: u64 = D | A | I | F;
    pub(crate) const SSBS: u64 = 1 << 12;
    pub(crate) const IL: u64 = 1 << 20;
    pub(crate) const PAN: u64 = 1 << 22;
    pub(crate) const UAO: u64 = 1 << 23;
    pub(crate) const DIT: u64 = 1 << 24;
    pub(crate) const NZCV: u64 = 0xf << 28;
    /// Those that [`super::Place::Pstate`] takes from SPSR_EL1 at a return.
    pub(crate) const RETURNED: u64 = DAIF | SSBS | IL | UAO | DIT;
}

/// The bits of SCTLR_EL1 that something looks at.
pub(crate) mod sctlr {
    pub(crate) const M: u64 = 1 << 0;
    pub(crate) const A: u64 = 1 << 1;
    pub(crate) const UMA: u64 = 1 << 9;
    pub(crate) const DZE: u64 = 1 << 14;
    pub(crate) const UCT: u64 = 1 << 15;
    pub(crate) const NTWI: u64 = 1 << 16;
    pub(crate) const NTWE: u64 = 1 << 18;
    pub(crate) const WXN: u64 = 1 << 19;
    pub(crate) const SPAN: u64 = 1 << 23;
    pub(crate) const UCI: u64 = 1 << 26;
    pub(crate) const DSSBS: u64 = 1 << 44;
    /// The bits of features that this CPU lacks and that then read as one: ITD, SED, EOS, TSCXT, EIS,
    /// nTLSMD, LSMAOE.
    pub(crate) const ONES: u64 = 1 << 7 | 1 << 8 | 1 << 11 | 1 << 20 | 1 << 22 | 1 << 28 | 1 << 29;
    /// The others that keep what is written: C, SA, SA0, nAA, EnDB, I, EnDA, EnIB, EnIA.
    pub(crate) const OTHERS: u64 =
        1 << 2 | 1 << 3 | 1 << 4 | 1 << 6 | 1 << 13 | 1 << 12 | 1 << 27 | 1 << 30 | 1 << 31;
    pub(crate) const WRITABLE: u64 =
        M | A | UMA | DZE | UCT | NTWI | NTWE | WXN | SPAN | UCI | DSSBS | OTHERS;
}

/// The bits of ACTLR_EL1, which are Apple's own: what the kernel of macOS sets for a thread of an Intel program.
pub(crate) mod actlr {
    /// Memory has x86's order. Here it always has (docs/interfaces.md, section 9, rule 9), so the bit is only kept.
    pub(crate) const ORDER: u64 = 1 << 1;
    /// Arithmetic sets PF and AF too: [`unit::Ctx::INTEL_FLAGS`].
    pub(crate) const FLAGS: u64 = 1 << 4;
}

/// The bits of TCR_EL1 that something here looks at: whether the top byte is no part of an address
/// in the low and the high half (TBI), and whether that holds for data alone (TBID).
pub(crate) mod tcr {
    pub(crate) const TBI: [u64; 2] = [1 << 37, 1 << 38];
    pub(crate) const TBID: [u64; 2] = [1 << 51, 1 << 52];
}

/// Whether the vCPU is at EL1.
pub(crate) fn at_el1(vcpu: &Vcpu) -> bool {
    vcpu.private.ctx.has(Ctx::EL1)
}

/// Whether arithmetic sets Intel's flags at EL1 or EL0. Nobody at EL1 looks for them.
pub(crate) fn has_intels_flags(vcpu: &Vcpu, el1: bool) -> bool {
    !el1 && Place::Actlr.get(vcpu) & actlr::FLAGS != 0
}

/// Makes `private.ctx` what the registers say, for `el1` or EL0. Bits that are not of here stay.
pub(crate) fn set_context(vcpu: &mut Vcpu, el1: bool) {
    let fpen = Place::Cpacr.get(vcpu) >> 20 & 3;
    let fp_trapped = match fpen {
        0b11 => false,
        0b01 => !el1,
        _ => true,
    };
    let tcr = Place::Tcr.get(vcpu);
    // Of the low half. Where TBI1 has the high half's top byte ignored too, each access to a tagged address
    // is done by hand.
    let tagged = tcr & tcr::TBI[0] != 0;
    let wxn = Place::Sctlr.get(vcpu) & sctlr::WXN != 0;
    let intel = has_intels_flags(vcpu, el1);
    let ctx = &mut vcpu.private.ctx;
    for (bit, on) in [
        (Ctx::EL1, el1),
        (Ctx::FP_TRAPPED, fp_trapped),
        (Ctx::TBI, tagged),
        (Ctx::WXN, wxn),
        (Ctx::INTEL_FLAGS, intel),
    ] {
        ctx.0 = if on { ctx.0 | bit.0 } else { ctx.0 & !bit.0 };
    }
}

/// PSTATE as [`Place::Pstate`] has it, wherever its bits are.
pub(crate) fn pstate(vcpu: &Vcpu) -> u64 {
    let here = Place::Pstate.get(vcpu);
    if at_el1(vcpu) {
        here
    } else {
        here & !psr::DIT | vcpu.cpu.dit & psr::DIT
    }
}

pub(crate) fn set_pstate(vcpu: &mut Vcpu, value: u64) {
    Place::Pstate.set(vcpu, value);
    vcpu.cpu.dit = value & psr::DIT;
}

/// The place of the stack pointer in use while it is not.
fn bank(el1: bool, own: bool) -> Place {
    if el1 && own {
        Place::SpEl1
    } else {
        Place::SpEl0
    }
}

/// SP_EL0 and SP_EL1, one of which is in use.
#[must_use]
pub fn stack_pointers(vcpu: &Vcpu) -> [u64; 2] {
    let used = bank(at_el1(vcpu), Place::Pstate.get(vcpu) & psr::SP != 0);
    [Place::SpEl0, Place::SpEl1].map(|place| {
        if place == used {
            vcpu.cpu.sp
        } else {
            place.get(vcpu)
        }
    })
}

/// Goes to a level and one of its stack pointers, and to the context that belongs to it.
pub(crate) fn go(vcpu: &mut Vcpu, el1: bool, own: bool) {
    let pstate = pstate(vcpu);
    let from = bank(at_el1(vcpu), pstate & psr::SP != 0);
    from.set(vcpu, vcpu.cpu.sp);
    vcpu.cpu.sp = bank(el1, own).get(vcpu);
    let own = if el1 && own { psr::SP } else { 0 };
    set_pstate(vcpu, pstate & !psr::SP | own);
    set_context(vcpu, el1);
}
