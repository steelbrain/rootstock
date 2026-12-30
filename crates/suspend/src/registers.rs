//! The registers of a vCPU that are only words, in the order in which they are written.
use a64::SysReg;
use el1::{INTEL_FLAGS, Place};

/// The register that the ARM system writes, and where `el1` has what is kept of it.
pub(crate) const REGISTERS: [(SysReg, Place); 40] = [
    (SysReg::SCTLR_EL1, Place::Sctlr),
    (SysReg::TCR_EL1, Place::Tcr),
    (SysReg::TTBR0_EL1, Place::Ttbr0),
    (SysReg::TTBR1_EL1, Place::Ttbr1),
    (SysReg::MAIR_EL1, Place::Mair),
    (SysReg::CPACR_EL1, Place::Cpacr),
    (SysReg::VBAR_EL1, Place::Vbar),
    (SysReg::ESR_EL1, Place::Esr),
    (SysReg::FAR_EL1, Place::Far),
    (SysReg::ELR_EL1, Place::Elr),
    (SysReg::SPSR_EL1, Place::Spsr),
    (SysReg::PAR_EL1, Place::Par),
    (SysReg::CONTEXTIDR_EL1, Place::Contextidr),
    (SysReg::CSSELR_EL1, Place::Csselr),
    (SysReg::CNTKCTL_EL1, Place::Cntkctl),
    (SysReg::CNTV_CVAL_EL0, Place::CntvCval),
    (SysReg::CNTV_CTL_EL0, Place::CntvCtl),
    (SysReg::CNTP_CVAL_EL0, Place::CntpCval),
    (SysReg::CNTP_CTL_EL0, Place::CntpCtl),
    (SysReg::APIAKEYLO_EL1, Place::ApiaKeyLo),
    (SysReg::APIAKEYHI_EL1, Place::ApiaKeyHi),
    (SysReg::APIBKEYLO_EL1, Place::ApibKeyLo),
    (SysReg::APIBKEYHI_EL1, Place::ApibKeyHi),
    (SysReg::APDAKEYLO_EL1, Place::ApdaKeyLo),
    (SysReg::APDAKEYHI_EL1, Place::ApdaKeyHi),
    (SysReg::APDBKEYLO_EL1, Place::ApdbKeyLo),
    (SysReg::APDBKEYHI_EL1, Place::ApdbKeyHi),
    (SysReg::APGAKEYLO_EL1, Place::ApgaKeyLo),
    (SysReg::APGAKEYHI_EL1, Place::ApgaKeyHi),
    (SysReg::MDSCR_EL1, Place::Mdscr),
    (SysReg::MDCCINT_EL1, Place::Mdccint),
    (SysReg::OSLAR_EL1, Place::OsLock),
    (SysReg::DBGBVR0_EL1, Place::Dbgbvr0),
    (SysReg::DBGBCR0_EL1, Place::Dbgbcr0),
    (SysReg::DBGBVR1_EL1, Place::Dbgbvr1),
    (SysReg::DBGBCR1_EL1, Place::Dbgbcr1),
    (SysReg::DBGWVR0_EL1, Place::Dbgwvr0),
    (SysReg::DBGWCR0_EL1, Place::Dbgwcr0),
    (SysReg::DBGWVR1_EL1, Place::Dbgwvr1),
    (SysReg::DBGWCR1_EL1, Place::Dbgwcr1),
];

/// Those that came later, in the order in which they did: each has made a new form, and has a word for each vCPU at its end.
pub(crate) const LATER: [(SysReg, Place); 2] = [
    (INTEL_FLAGS, Place::IntelFlags),
    (SysReg::ACTLR_EL1, Place::Actlr),
];
