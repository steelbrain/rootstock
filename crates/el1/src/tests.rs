extern crate std;

use std::boxed::Box;
use std::collections::BTreeMap;
use std::format;
use std::string::ToString;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};
use std::vec::Vec;

use a64::{SysOp, SysReg};
use gic::{Cpu as GicCpu, Frame, Gic, Kicks, Numbering, Spi};
use mmu::Regime;
use state::Vcpu;
use unit::Ctx;

use crate::identity::Absent;
use crate::place::{at_el1, psr};
use crate::psci::{Call, Power, hvc};
use crate::*;

const IDENTITY: Identity = Identity {
    pa_bits: 40,
    wide: false,
    counter_hz: 24_000_000,
    midr: identity::MIDR,
    code_line: 64,
    absent: Absent {
        pan: false,
        uao: false,
        lse2: false,
        cryptography: false,
        halves: false,
    },
    numbering: Numbering::By16,
    before: None,
};
const VECTORS: u64 = 0xffff_8000_0010_0000;
/// What SCTLR_EL1 has at a reset, as the manual has it for a CPU without these features.
const SCTLR_RESET: u64 = 0x30d0_0980;
const FAULT: Fault = Fault {
    reason: Reason::Translation,
    level: 2,
};

/// One vCPU, and an interrupt controller for two.
struct Fixture {
    vcpu: Box<Vcpu>,
    gic: Gic<'static>,
    now: u64,
}

impl Fixture {
    /// `ERET` to where there is an instruction.
    fn eret(&mut self) -> u64 {
        eret(&mut self.vcpu, |_, _| Ok(()))
    }

    fn new() -> Fixture {
        let cpus: Vec<GicCpu> = (0..2).map(|_| GicCpu::new()).collect();
        let spis: Vec<Spi> = (0..32).map(|_| Spi::new()).collect();
        let gic = Gic::new(cpus.leak(), spis.leak()).unwrap_or_else(|_| panic!("a good size"));
        let mut vcpu = Box::new(Vcpu::RESET);
        vcpu.cpu.excl_addr = 0;
        let mut fixture = Fixture {
            vcpu,
            gic,
            now: 1000,
        };
        fixture.reset(0x4000_0000, 7);
        fixture.set(SysReg::VBAR_EL1, VECTORS);
        fixture.set(SysReg::CPACR_EL1, 3 << 20);
        fixture
    }

    fn parts(&mut self) -> (&mut Vcpu, Machine<'_>) {
        let machine = Machine {
            identity: &IDENTITY,
            gic: &self.gic,
            number: 0,
            now: self.now,
        };
        (&mut self.vcpu, machine)
    }

    fn reset(&mut self, pc: u64, x0: u64) {
        let (vcpu, machine) = self.parts();
        assert_eq!(reset(vcpu, &machine, pc, x0), Kicks::NONE);
    }

    fn read(&mut self, register: SysReg) -> Result<u64, Why> {
        let (vcpu, machine) = self.parts();
        read(vcpu, &machine, register).map_err(|refused| refused.why)
    }

    fn write(&mut self, register: SysReg, value: u64) -> Result<Effect, Why> {
        let (vcpu, machine) = self.parts();
        write(vcpu, &machine, register, value).map_err(|refused| refused.why)
    }

    fn get(&mut self, register: SysReg) -> u64 {
        self.read(register).unwrap()
    }

    fn set(&mut self, register: SysReg, value: u64) {
        let _ = self.write(register, value).unwrap();
    }

    /// `MSR` with an immediate, by its word.
    fn immediate(&mut self, op1: u16, op2: u16, imm: u16) -> Result<Effect, Why> {
        self.write(SysReg::new(0, op1, 4, imm, op2), 0)
    }

    fn interrupt(&mut self) -> Option<u64> {
        let (vcpu, machine) = self.parts();
        interrupt(vcpu, machine.gic, machine.number)
    }

    fn update(&mut self) -> Option<u64> {
        let (vcpu, machine) = self.parts();
        timer::update(vcpu, &machine)
    }

    fn wakes(&mut self) -> bool {
        let (vcpu, machine) = self.parts();
        wakes(vcpu, &machine)
    }

    /// To a program at `pc`, with these bits of PSTATE.
    fn drop_to_el0(&mut self, pc: u64, psr: u64) {
        self.set(SysReg::ELR_EL1, pc);
        self.set(SysReg::SPSR_EL1, psr);
        assert_eq!(self.eret(), pc);
        assert!(!at_el1(&self.vcpu));
    }

    fn raise(&mut self, trap: Trap) -> u64 {
        raise(&mut self.vcpu, trap)
    }

    /// ESR_EL1's class and ISS.
    fn syndrome(&mut self) -> (u64, u64) {
        let esr = self.get(SysReg::ESR_EL1);
        assert_eq!(esr >> 25 & 1, 1, "all instructions have 32 bits");
        (esr >> 26, esr & 0x1ff_ffff)
    }

    /// Turns interrupt `intid` on, in group 1 or 0, for vCPU 0 and at the CPU interface.
    fn listen(&mut self, intid: u32, group1: bool) {
        let both = |gic: &Gic<'_>, offset: u32, value: u64| {
            let _ = gic
                .write(Frame::Redistributors, 0x1_0000 + offset, 4, value)
                .unwrap();
        };
        let _ = self.gic.write(Frame::Distributor, 0, 4, 0x33).unwrap();
        let _ = self.gic.write(Frame::Redistributors, 0x14, 4, 0).unwrap();
        both(&self.gic, 0x80, if group1 { 0xffff_ffff } else { 0 });
        both(&self.gic, 0x100, 1 << intid);
        self.set(SysReg::ICC_PMR_EL1, 0xff);
        self.set(SysReg::ICC_IGRPEN0_EL1, 1);
        self.set(SysReg::ICC_IGRPEN1_EL1, 1);
    }
}

const UAO: (u16, u16) = (0, 3);
const PAN: (u16, u16) = (0, 4);
const SPSEL: (u16, u16) = (0, 5);
const SSBS: (u16, u16) = (3, 1);
const DIT: (u16, u16) = (3, 2);
const TCO: (u16, u16) = (3, 4);
const DAIF_SET: (u16, u16) = (3, 6);
const DAIF_CLR: (u16, u16) = (3, 7);

fn word(register: SysReg, read: bool, rt: u32) -> u32 {
    0xd500_0000 | u32::from(read) << 21 | u32::from(register.0) << 5 | rt
}

// ------------------------------------------------------------------ the table

/// Registers that are left out, by the starts or parts of their names, with the reason. A name that
/// begins with `*` may stand anywhere.
const LEFT_OUT: &[(&str, &[&str])] = &[
    (
        "of EL2 and EL3, which this CPU doesn't have",
        &[
            "*_EL2", "*_EL3", "*_EL12", "*_EL02", "SP_EL1", "SPSR_irq", "SPSR_abt", "SPSR_und",
            "SPSR_fiq", "CNTPS_",
        ],
    ),
    (
        "breakpoints past the six and watchpoints past the four that ID_AA64DFR0_EL1 tells of",
        &["DBGBVR", "DBGBCR", "DBGWVR", "DBGWCR"],
    ),
    (
        "for a debugger outside, which there is none of",
        &[
            "OSDTR",
            "OSECCR",
            "DBGPRCR",
            "DBGCLAIM",
            "DBGAUTHSTATUS",
            "DSPSR_EL0",
            "DLR_EL0",
        ],
    ),
    ("no FEAT_Debugv8p9", &["MDSELR", "MDSTEPOP"]),
    ("no performance monitor", &["PM", "SPM"]),
    ("no statistical profiling", &["PMS", "PMB"]),
    ("no trace", &["TRC", "TRB", "TRFCR", "TRCEXT"]),
    ("no branch record", &["BRB"]),
    ("no activity monitors", &["AMC", "AMEV", "AMUSER"]),
    ("no memory partitioning", &["MPAM"]),
    ("no memory tags", &["GCR_", "RGSR", "TFSR", "GMID", "TCO"]),
    (
        "no SVE and no SME",
        &["ZCR", "SMCR", "SMPRI", "SMIDR", "SVCR", "TPIDR2", "FPMR"],
    ),
    ("no FEAT_RAS", &["ERR", "ERX", "DISR"]),
    ("no FEAT_LOR", &["LOR"]),
    ("no FEAT_CSV2_2", &["SCXTNUM"]),
    ("no FEAT_RNG", &["RNDR"]),
    ("no FEAT_NMI", &["ALLINT", "ICC_NMIAR1"]),
    ("no FEAT_ECV", &["CNTPCTSS", "CNTVCTSS"]),
    ("no FEAT_LS64_ACCDATA", &["ACCDATA"]),
    ("no FEAT_CCIDX", &["CCSIDR2"]),
    ("no FEAT_GCS", &["GCS"]),
    (
        "no FEAT_TCR2, FEAT_SCTLR2, FEAT_AIE",
        &["TCR2", "SCTLR2", "MAIR2", "AMAIR2"],
    ),
    (
        "no permission indirection or overlays",
        &["PIR", "POR", "S2POR", "DPO"],
    ),
    ("no FEAT_THE", &["RCW"]),
    ("no FEAT_SRMASK", &["*MASK_EL1", "*ALIAS_EL1"]),
    ("no FEAT_PFAR", &["PFAR"]),
    (
        "five priority bits need one register each for active priorities",
        &[
            "ICC_AP0R1",
            "ICC_AP0R2",
            "ICC_AP0R3",
            "ICC_AP1R1",
            "ICC_AP1R2",
            "ICC_AP1R3",
        ],
    ),
    (
        "a GICv5",
        &[
            "ICC_PPI",
            "ICC_IDR0",
            "ICC_HPPIR_",
            "ICC_ICSR",
            "ICC_IAFFIDR",
            "ICC_APR",
            "ICC_CR0",
            "ICC_PCR",
        ],
    ),
    (
        "where the CPU starts is the machine's to say",
        &["RVBAR", "RMR_"],
    ),
    (
        "extensions of 2025 and 2026, which the decoder leaves out as well",
        &[
            "TPCR", "IRTBR", "LDSTT", "FGDT", "AFGDT", "STINDEX", "TINDEX", "TTTBR", "TLBIDIDR",
            "TPIDR3", "CCONTIDR",
        ],
    ),
];

fn left_out(name: &str) -> Option<&'static str> {
    LEFT_OUT
        .iter()
        .find(|(_, patterns)| {
            patterns
                .iter()
                .any(|pattern| match pattern.strip_prefix('*') {
                    Some(part) => name.contains(part),
                    None => name.starts_with(pattern),
                })
        })
        .map(|(reason, _)| *reason)
}

fn all_numbers() -> impl Iterator<Item = SysReg> {
    (0x8000..=u16::MAX).map(SysReg)
}

#[test]
fn every_register_with_a_name_is_listed_or_left_out_for_a_reason() {
    let mut at_el1 = Fixture::new();
    let (mut both, mut neither) = (Vec::new(), Vec::new());
    for register in all_numbers() {
        for write in [false, true] {
            let Some(name) = register.name(write) else {
                continue;
            };
            let why = if write {
                at_el1.write(register, 0).err()
            } else {
                at_el1.read(register).err()
            };
            match (why == Some(Why::Missing), left_out(name)) {
                (true, None) => neither.push(name),
                (false, Some(_)) => both.push(name),
                (true, Some(_)) | (false, None) => {}
            }
        }
    }
    assert!(neither.is_empty(), "neither: {neither:?}");
    // The first two breakpoints and watchpoints are there; the patterns name all of them.
    both.retain(|name| !name.starts_with("DBG") || !name.contains(['0', '1']));
    assert!(both.is_empty(), "both: {both:?}");
}

/// Arm names a register for `MRS` alone where it is not written, and the other way round.
#[test]
fn a_register_is_read_and_written_where_arm_has_it_so() {
    let mut fixture = Fixture::new();
    for register in all_numbers() {
        // Apple's own has no name of Arm's.
        if fixture.read(register).err() == Some(Why::Missing) || register == INTEL_FLAGS {
            continue;
        }
        for write in [false, true] {
            let why = if write {
                fixture.write(register, 0).err()
            } else {
                fixture.read(register).err()
            };
            // Whoever starts the machine writes this one, and a kernel never.
            let firmware = write && register == SysReg::CNTFRQ_EL0;
            // The range for identification has numbers without a name.
            let allowed = !firmware
                && (register.name(write).is_some() || !write && register.name(true).is_none());
            let expected = (!allowed).then_some(Why::Direction);
            // SPSel was written just now, and with it SP_EL0's name went.
            assert_eq!(why, expected, "{register}, write: {write}");
            fixture.set(SysReg::SPSEL, 1);
            fixture.set(SysReg::CPACR_EL1, 3 << 20);
        }
    }
}

/// The kernel of macOS goes from a thread of an Intel program to one of another, and back. It stops if either is refused.
#[test]
fn the_register_for_intel_programs_keeps_what_each_thread_had_and_is_for_the_kernel_alone() {
    let mut fixture = Fixture::new();
    assert_eq!(fixture.get(INTEL_FLAGS), 0);
    let mut threads = [0, 1, 2, 3, u64::MAX];
    for turn in 0..12 {
        let its = &mut threads[turn % 5];
        fixture.set(INTEL_FLAGS, *its);
        *its = fixture.get(INTEL_FLAGS);
    }
    assert_eq!(threads, [0, 1, 2, 3, u64::MAX]);
    fixture.drop_to_el0(0x1000, 0);
    assert_eq!(fixture.read(INTEL_FLAGS), Err(Why::Level));
    assert_eq!(fixture.write(INTEL_FLAGS, 1).err(), Some(Why::Level));
}

#[test]
fn a_register_without_a_name_is_refused_by_its_numbers() {
    let mut fixture = Fixture::new();
    let (vcpu, machine) = fixture.parts();
    let unknown = SysReg::new(3, 4, 15, 1, 4);
    let refused = read(vcpu, &machine, unknown).unwrap_err();
    assert_eq!(refused.why, Why::Missing);
    assert_eq!(
        refused.to_string(),
        "a read of S3_4_c15_c1_4, which this CPU doesn't have"
    );
    let refused = write(vcpu, &machine, SysReg::MIDR_EL1, 0).unwrap_err();
    assert_eq!(refused.why, Why::Direction);
    assert!(refused.write);
}

/// Writes to one register and looks at all of them: only registers that are views of one another may
/// change together.
#[test]
fn no_two_registers_share_a_place() {
    let views: &[&[SysReg]] = &[
        &[
            SysReg::CNTV_CTL_EL0,
            SysReg::CNTV_TVAL_EL0,
            SysReg::CNTV_CVAL_EL0,
        ],
        &[
            SysReg::CNTP_CTL_EL0,
            SysReg::CNTP_TVAL_EL0,
            SysReg::CNTP_CVAL_EL0,
        ],
        &[SysReg::CSSELR_EL1, SysReg::CCSIDR_EL1],
        &[SysReg::OSLAR_EL1, SysReg::OSLSR_EL1],
    ];
    let icc = |r: SysReg| {
        let name = r.name(false).or(r.name(true));
        name.is_some_and(|name| name.starts_with("ICC_"))
    };
    let mut fixture = Fixture::new();
    let listed: Vec<SysReg> = all_numbers()
        .filter(|&r| !icc(r) && fixture.read(r).err() != Some(Why::Missing))
        .collect();
    let values = |fixture: &mut Fixture| -> BTreeMap<u16, u64> {
        listed
            .iter()
            .filter_map(|&r| Some((r.0, fixture.read(r).ok()?)))
            .collect()
    };
    let mut writes = 0;
    for &register in &listed {
        let mut fixture = Fixture::new();
        let before = values(&mut fixture);
        let old = before.get(&register.0).copied().unwrap_or(0);
        if fixture.write(register, !old).is_err() {
            continue;
        }
        writes += 1;
        for (other, value) in values(&mut fixture) {
            let other = SysReg(other);
            let related = |set: &&[SysReg]| set.contains(&register) && set.contains(&other);
            // Some can be read under one setting and not under another.
            if let Some(&old) = before.get(&other.0)
                && other != register
                && !views.iter().any(related)
            {
                assert_eq!(value, old, "a write to {register} changed {other}");
            }
        }
    }
    assert!(writes > 50, "{writes}");
}

#[test]
fn what_is_written_is_read_back_but_for_bits_the_cpu_does_not_have() {
    let all = u64::MAX;
    let mut fixture = Fixture::new();
    for (register, value, back) in [
        (SysReg::VBAR_EL1, all, !0x7ff),
        (SysReg::ELR_EL1, all, all),
        (SysReg::FAR_EL1, all, all),
        (SysReg::SPSR_EL1, all, 0xffff_ffff),
        (SysReg::MAIR_EL1, all, all),
        (SysReg::CONTEXTIDR_EL1, all, 0xffff_ffff),
        (SysReg::TPIDR_EL0, all, all),
        (SysReg::TPIDRRO_EL0, all, all),
        (SysReg::TPIDR_EL1, all, all),
        (SysReg::SP_EL0, all, all),
        (SysReg::APIAKEYLO_EL1, all, all),
        (SysReg::APIAKEYHI_EL1, all, all),
        (SysReg::APIBKEYLO_EL1, all, all),
        (SysReg::APIBKEYHI_EL1, all, all),
        (SysReg::APDAKEYLO_EL1, all, all),
        (SysReg::APDAKEYHI_EL1, all, all),
        (SysReg::APDBKEYLO_EL1, all, all),
        (SysReg::APDBKEYHI_EL1, all, all),
        (SysReg::APGAKEYLO_EL1, all, all),
        (SysReg::APGAKEYHI_EL1, all, all),
        (SysReg::CNTP_CVAL_EL0, all, all),
        (SysReg::CNTV_CVAL_EL0, all, all),
        (SysReg::CPACR_EL1, all, 3 << 20),
        (SysReg::NZCV, all, 0xf << 28),
        (SysReg::DAIF, all, 0xf << 6),
        (SysReg::PAN, all, 1 << 22),
        (SysReg::UAO, all, 1 << 23),
        (SysReg::DIT, all, 1 << 24),
        (SysReg::SSBS, all, 1 << 12),
        (SysReg::FPCR, all, 0x07ff_0000),
        (SysReg::FPSR, all, 0x0800_009f),
        (SysReg::ACTLR_EL1, all, 0),
        (SysReg::SCTLR_EL1, 0, SCTLR_RESET & !(1 << 23)),
        // No CnP.
        (SysReg::TTBR0_EL1, all, !1),
        // Neither the CPU's own flags (HA, HD) nor 52-bit addresses (DS).
        (SysReg::TCR_EL1, 1 << 39 | 1 << 40 | 1 << 59 | 25, 25),
    ] {
        fixture.set(register, value);
        assert_eq!(fixture.get(register), back, "{register}");
    }
}

/// Every bit of these by itself, so that the masks are right to the last one.
#[test]
fn a_control_register_keeps_the_bits_of_what_the_cpu_has() {
    let sctlr = [
        0, 1, 2, 3, 4, 6, 9, 12, 13, 14, 15, 16, 18, 19, 23, 26, 27, 30, 31, 44,
    ];
    let sctlr_ones = [7, 8, 11, 20, 22, 28, 29];
    let tcr: Vec<u32> = (0..=5)
        .chain(7..=34)
        .chain(36..=38)
        .chain([41, 42, 51, 52, 55, 56])
        .collect();
    let mdscr = [0, 12, 13, 15];
    let control = |from, to| (from..=to).collect::<Vec<u32>>();
    let breakpoint = [control(0, 2), control(5, 8), control(13, 23)].concat();
    let watchpoint = [control(0, 20), control(24, 28)].concat();
    for (register, kept, ones) in [
        (SysReg::SCTLR_EL1, &sctlr[..], &sctlr_ones[..]),
        (SysReg::TCR_EL1, &tcr, &[]),
        (SysReg::MDSCR_EL1, &mdscr, &[]),
        (SysReg::DBGBCR0_EL1, &breakpoint, &[]),
        (SysReg::DBGBCR5_EL1, &breakpoint, &[]),
        (SysReg::DBGWCR0_EL1, &watchpoint, &[]),
        (SysReg::DBGWCR3_EL1, &watchpoint, &[]),
        (SysReg::DBGBVR5_EL1, &control(2, 63), &[]),
        (SysReg::DBGWVR3_EL1, &control(2, 63), &[]),
        (SysReg::MDCCINT_EL1, &[29, 30], &[]),
        (SysReg::CSSELR_EL1, &control(0, 3), &[]),
        (SysReg::CNTKCTL_EL1, &control(0, 9), &[]),
        (SysReg::ESR_EL1, &control(0, 55), &[]),
        (SysReg::PAR_EL1, &control(0, 63), &[]),
    ] {
        let mut fixture = Fixture::new();
        let always = ones.iter().fold(0, |bits, bit| bits | 1 << bit);
        for bit in 0..64 {
            fixture.set(register, 1 << bit);
            let kept = if kept.contains(&bit) { 1 << bit } else { 0 };
            assert_eq!(
                fixture.get(register),
                kept | always,
                "{register}, bit {bit}"
            );
        }
    }
}

#[test]
fn the_registers_that_translated_code_uses_are_the_fields_of_the_vcpu() {
    let mut fixture = Fixture::new();
    fixture.vcpu.cpu.tpidr_el0 = 1;
    fixture.vcpu.shown.tpidrro_el0 = 2;
    fixture.vcpu.private.tpidr_el1 = 3;
    fixture.vcpu.private.pan = 1;
    assert_eq!(fixture.get(SysReg::TPIDR_EL0), 1);
    assert_eq!(fixture.get(SysReg::TPIDRRO_EL0), 2);
    assert_eq!(fixture.get(SysReg::TPIDR_EL1), 3);
    assert_eq!(fixture.get(SysReg::PAN), 1 << 22);
    fixture.set(SysReg::PAN, 0);
    assert_eq!(fixture.vcpu.private.pan, 0);
    fixture.set(SysReg::TPIDRRO_EL0, 9);
    assert_eq!(fixture.vcpu.shown.tpidrro_el0, 9);
}

#[test]
fn a_plain_register_is_where_it_is_said_to_be() {
    let mut fixture = Fixture::new();
    let mut plains = 0;
    for register in all_numbers() {
        let Some(plain) = plain(register) else {
            continue;
        };
        if plain.asks == u64::MAX {
            continue;
        }
        plains += 1;
        let before = word_at(&fixture.vcpu, plain.offset);
        let value = 0x1234_5678_9abc_def0 + plain.offset as u64;
        let value = value & !plain.asks | before & plain.asks;
        let context = fixture.vcpu.private.ctx;
        let effect = fixture.write(register, value);
        assert_eq!(effect, Ok(Effect::Nothing), "{register}");
        assert_eq!(fixture.vcpu.private.ctx, context, "{register}");
        let kept = word_at(&fixture.vcpu, plain.offset);
        assert_eq!(kept, value & plain.writable | plain.ones, "{register}");
    }
    assert!(plains >= 15, "{plains}");
    let asks = |register| plain(register).map(|plain| plain.asks);
    assert_eq!(asks(SysReg::SPSR_EL1), Some(0));
    // The MMU, no write and execute, and alignment, which nobody checks.
    assert_eq!(asks(SysReg::SCTLR_EL1), Some(1 << 0 | 1 << 19 | 1 << 1));
    for register in [SysReg::TTBR0_EL1, SysReg::CNTV_CVAL_EL0, SysReg::CPACR_EL1] {
        let all = Some(u64::MAX);
        assert_eq!(asks(register), all, "{register} can be read alone");
    }
    for register in [SysReg::MIDR_EL1, SysReg::SP_EL0, SysReg::ICC_IAR1_EL1] {
        assert_eq!(plain(register), None, "{register}");
    }
}

/// The word `at` bytes into the vCPU.
fn word_at(vcpu: &Vcpu, at: usize) -> u64 {
    use core::mem::offset_of;
    use state::{Cpu, Private, Shown};
    let regs = offset_of!(Vcpu, private) + offset_of!(Private, regs);
    let fields = [
        (offset_of!(Cpu, tpidr_el0), vcpu.cpu.tpidr_el0),
        (
            offset_of!(Vcpu, shown) + offset_of!(Shown, tpidrro_el0),
            vcpu.shown.tpidrro_el0,
        ),
        (
            offset_of!(Vcpu, private) + offset_of!(Private, tpidr_el1),
            vcpu.private.tpidr_el1,
        ),
    ];
    fields
        .iter()
        .find(|field| field.0 == at)
        .map_or_else(|| vcpu.private.regs[(at - regs) / 8], |field| field.1)
}

#[test]
fn a_write_that_asks_for_what_nobody_does_is_told_of() {
    // Access flags set by the CPU, big-endian data, alignment checks, a breakpoint.
    assert_eq!(unmet(SysReg::TCR_EL1, 1 << 39 | 25), 1 << 39);
    assert_eq!(unmet(SysReg::SCTLR_EL1, SCTLR_RESET | 1 << 25 | 5), 1 << 25);
    assert_eq!(unmet(SysReg::SCTLR_EL1, SCTLR_RESET | 2), 2);
    assert_eq!(unmet(SysReg::SCTLR_EL1, SCTLR_RESET & !(1 << 28)), 1 << 28);
    for (_, control) in BREAKPOINTS.into_iter().chain(WATCHPOINTS) {
        assert_eq!(unmet(control, 0b101), 0, "{control}");
        // For EL1 too, and linked to a context.
        assert_eq!(unmet(control, 1 << 20 | 0b111), 1 << 20 | 2, "{control}");
    }
    // Neither steps nor the debugger's own channel are anything to tell of.
    assert_eq!(unmet(SysReg::MDSCR_EL1, 1 << 13 | 1), 0);
    assert_eq!(unmet(SysReg::ACTLR_EL1, 2), 2);
    assert_eq!(unmet(SysReg::MDCCSR_EL0, 0), 0);
    assert_eq!(unmet(SysReg::DBGDTRTX_EL0, 65), 0);
    assert_eq!(unmet(SysReg::UAO, 1 << 23), 1 << 23);
    assert_eq!(unmet(SysReg::ELR_EL1, u64::MAX), 0);
}

// ------------------------------------------------------------------ effects

#[test]
fn only_a_change_that_matters_to_paging_is_told_as_one() {
    let mut fixture = Fixture::new();
    let on = SCTLR_RESET | 1 << 2 | 1;
    assert_eq!(fixture.write(SysReg::SCTLR_EL1, on), Ok(Effect::Paging));
    assert_eq!(fixture.write(SysReg::SCTLR_EL1, on), Ok(Effect::Nothing));
    // Pointer authentication's keys, which macOS turns on and off all the time.
    let keys = on | 1 << 31;
    assert_eq!(fixture.write(SysReg::SCTLR_EL1, keys), Ok(Effect::Nothing));
    assert_eq!(fixture.write(SysReg::TTBR0_EL1, 0x5000), Ok(Effect::Paging));
    assert_eq!(
        fixture.write(SysReg::TTBR0_EL1, 0x5000),
        Ok(Effect::Nothing)
    );
    assert_eq!(fixture.write(SysReg::TTBR1_EL1, 0x5000), Ok(Effect::Paging));
    assert_eq!(fixture.write(SysReg::MAIR_EL1, 0xff), Ok(Effect::Paging));
    assert_eq!(fixture.write(SysReg::TCR_EL1, 25), Ok(Effect::Paging));
    // M and WXN.
    for bit in 0..64 {
        let mut fixture = Fixture::new();
        let effect = fixture.write(SysReg::SCTLR_EL1, SCTLR_RESET ^ 1 << bit);
        let paging = matches!(bit, 0 | 19);
        assert_eq!(effect == Ok(Effect::Paging), paging, "bit {bit}");
    }
    for register in [SysReg::TTBR0_EL1, SysReg::TTBR1_EL1, SysReg::MAIR_EL1] {
        for bit in 1..64 {
            fixture.set(register, 0);
            assert_eq!(fixture.write(register, 1 << bit), Ok(Effect::Paging));
        }
    }
}

#[test]
fn paging_gives_the_mmu_what_the_kernel_wrote() {
    let mut fixture = Fixture::new();
    // 16 KiB pages, 47 bits in both halves.
    let tcr = 17 | 17 << 16 | 2 << 14 | 1 << 30 | 2 << 32 | 1 << 36;
    fixture.set(SysReg::TCR_EL1, tcr);
    fixture.set(SysReg::TTBR0_EL1, 0x1234_0000_4001_0000);
    fixture.set(SysReg::TTBR1_EL1, 0x4002_0000);
    fixture.set(SysReg::MAIR_EL1, 0x44ff);
    fixture.set(SysReg::SCTLR_EL1, SCTLR_RESET | 1);
    // `mmu` has this crate as it is without its tests, whose types are others.
    let its = paging(&fixture.vcpu, &IDENTITY);
    let registers = mmu::Registers {
        sctlr: its.sctlr,
        tcr: its.tcr,
        ttbr0: its.ttbr0,
        ttbr1: its.ttbr1,
        mair: its.mair,
        pa_bits: its.pa_bits,
        wide: false,
    };
    let regime = Regime::new(&registers).unwrap();
    assert!(regime.on);
    assert_eq!(
        (regime.asid, regime.mair, regime.pa_bits),
        (0x1234, 0x44ff, 40)
    );
    assert_eq!(
        regime.low.map(|half| (half.table, half.bits)),
        Some((0x4001_0000, 47))
    );
    assert_eq!(
        regime.high.map(|half| (half.table, half.bits)),
        Some((0x4002_0000, 47))
    );
}

#[test]
fn code_found_while_written_pages_may_run_is_not_found_when_they_may_not() {
    let mut fixture = Fixture::new();
    let wxn = |fixture: &Fixture| fixture.vcpu.private.ctx.has(Ctx::WXN);
    assert!(!wxn(&fixture));
    fixture.set(SysReg::SCTLR_EL1, SCTLR_RESET | 1 << 19);
    assert!(wxn(&fixture));
    fixture.drop_to_el0(0x1000, 0);
    assert!(wxn(&fixture));
}

#[test]
fn floating_point_traps_as_the_kernel_says_for_each_level() {
    let trapped = |fixture: &Fixture| fixture.vcpu.private.ctx.has(Ctx::FP_TRAPPED);
    for (fpen, el1, el0) in [
        (0, true, true),
        (1, false, true),
        (2, true, true),
        (3, false, false),
    ] {
        let mut fixture = Fixture::new();
        fixture.set(SysReg::CPACR_EL1, 0);
        let effect = fixture.write(SysReg::CPACR_EL1, fpen << 20).unwrap();
        assert_eq!(effect == Effect::Reenter, fpen != 0);
        assert_eq!(trapped(&fixture), el1, "{fpen} at EL1");
        fixture.drop_to_el0(0x1000, 0);
        assert_eq!(trapped(&fixture), el0, "{fpen} at EL0");
        assert_eq!(fixture.read(SysReg::FPCR).is_err(), el0);
        fixture.raise(Trap::Svc(0));
        assert_eq!(trapped(&fixture), el1, "{fpen} back at EL1");
    }
}

#[test]
fn the_context_has_tags_where_the_low_half_has() {
    let tagged = |fixture: &Fixture| fixture.vcpu.private.ctx.has(Ctx::TBI);
    for (tcr, tags) in [(0, false), (1 << 37, true), (1 << 38, false)] {
        let mut fixture = Fixture::new();
        fixture.set(SysReg::TCR_EL1, tcr);
        assert_eq!(tagged(&fixture), tags);
        fixture.drop_to_el0(0x1000, 0);
        assert_eq!(tagged(&fixture), tags);
    }
}

#[test]
fn bits_of_the_context_that_are_others_stay() {
    let mut fixture = Fixture::new();
    fixture.vcpu.private.ctx = fixture.vcpu.private.ctx.with(Ctx(1 << 30));
    fixture.drop_to_el0(0x1000, 0);
    fixture.raise(Trap::Svc(0));
    assert_eq!(fixture.vcpu.private.ctx, Ctx(1 << 30).with(Ctx::EL1));
}

// ------------------------------------------------------------------ PSTATE

#[test]
fn each_immediate_form_changes_its_own_field() {
    let mut fixture = Fixture::new();
    for (form, imm, register, value) in [
        (DAIF_CLR, 0xf, SysReg::DAIF, 0),
        (DAIF_SET, 0b0010, SysReg::DAIF, 1 << 7),
        (DAIF_SET, 0b1101, SysReg::DAIF, 0xf << 6),
        (DAIF_CLR, 0b0001, SysReg::DAIF, 0xe << 6),
        (PAN, 1, SysReg::PAN, 1 << 22),
        (PAN, 0, SysReg::PAN, 0),
        (UAO, 1, SysReg::UAO, 1 << 23),
        (DIT, 1, SysReg::DIT, 1 << 24),
        (SSBS, 1, SysReg::SSBS, 1 << 12),
        (SSBS, 0, SysReg::SSBS, 0),
        (UAO, 0, SysReg::UAO, 0),
        (DIT, 0, SysReg::DIT, 0),
    ] {
        let _ = fixture.immediate(form.0, form.1, imm).unwrap();
        assert_eq!(fixture.get(register), value, "{register}");
    }
    assert_eq!(fixture.immediate(TCO.0, TCO.1, 1), Err(Why::Missing));
}

#[test]
fn what_a_program_does_to_dit_by_itself_is_saved_and_comes_back() {
    let mut fixture = Fixture::new();
    for (before, after) in [(0, psr::DIT), (psr::DIT, 0)] {
        fixture.drop_to_el0(0x1000, before);
        assert_eq!(fixture.vcpu.cpu.dit, before);
        // As its units do it.
        fixture.vcpu.cpu.dit = after;
        assert_eq!(fixture.get(SysReg::DIT), after);
        fixture.raise(Trap::Brk(0));
        assert_eq!(fixture.get(SysReg::SPSR_EL1) & psr::DIT, after);
        assert_eq!(fixture.get(SysReg::DIT), after, "DIT stays");
        // The kernel's own is another one from here on.
        fixture.set(SysReg::DIT, before);
        eret(&mut fixture.vcpu, |_, _| Ok(()));
        assert_eq!(fixture.vcpu.cpu.dit, after);
        fixture.raise(Trap::Brk(0));
    }
}

#[test]
fn the_stack_pointer_in_use_changes_with_spsel() {
    let mut fixture = Fixture::new();
    fixture.vcpu.cpu.sp = 0x1000;
    fixture.set(SysReg::SP_EL0, 0x2000);
    assert_eq!(fixture.vcpu.cpu.sp, 0x1000);
    let effect = fixture.immediate(SPSEL.0, SPSEL.1, 0);
    assert_eq!(effect, Ok(Effect::Reenter));
    assert_eq!(fixture.vcpu.cpu.sp, 0x2000);
    // The one in use has no other name.
    assert_eq!(fixture.read(SysReg::SP_EL0), Err(Why::Level));
    assert_eq!(fixture.write(SysReg::SP_EL0, 0), Err(Why::Level));
    fixture.vcpu.cpu.sp = 0x2010;
    assert_eq!(fixture.write(SysReg::SPSEL, 0), Ok(Effect::Nothing));
    assert_eq!(fixture.write(SysReg::SPSEL, 1), Ok(Effect::Reenter));
    assert_eq!(fixture.vcpu.cpu.sp, 0x1000);
    assert_eq!(fixture.get(SysReg::SP_EL0), 0x2010);
    assert_eq!(fixture.get(SysReg::CURRENTEL), 4);
}

// ------------------------------------------------------------------ exceptions

#[test]
fn a_system_call_comes_from_a_program_and_goes_back_behind_it() {
    let mut fixture = Fixture::new();
    fixture.vcpu.cpu.sp = 0xffff_8000_0000_1000;
    fixture.set(SysReg::SP_EL0, 0x7000);
    fixture.drop_to_el0(0x1000, 0x6000_0000);
    assert_eq!(fixture.vcpu.cpu.sp, 0x7000);
    fixture.vcpu.cpu.sp = 0x6ff0;
    assert_eq!(fixture.raise(Trap::Svc(0x80)), VECTORS + 0x400);
    assert_eq!(fixture.vcpu.cpu.pc, VECTORS + 0x400);
    assert_eq!(fixture.syndrome(), (0x15, 0x80));
    assert_eq!(fixture.get(SysReg::ELR_EL1), 0x1004);
    assert_eq!(fixture.get(SysReg::SPSR_EL1), 0x6000_0000);
    assert_eq!(fixture.get(SysReg::SP_EL0), 0x6ff0);
    assert_eq!(fixture.vcpu.cpu.sp, 0xffff_8000_0000_1000);
    assert_eq!(fixture.get(SysReg::DAIF), 0xf << 6);
    assert_eq!(fixture.get(SysReg::SPSEL), 1);
    assert_eq!(fixture.eret(), 0x1004);
    assert_eq!(fixture.vcpu.cpu.sp, 0x6ff0);
}

/// Whether the vCPU steps where it is, and if so, whether it has an instruction to do first, as whoever runs it asks.
fn steps(fixture: &mut Fixture) -> Option<bool> {
    let vcpu = &mut fixture.vcpu;
    let may = vcpu.private.ctx.has(Ctx::SINGLE_STEP);
    let to_step = may.then(|| to_step(vcpu)).flatten();
    assert_eq!(vcpu.private.ctx.has(Ctx::SINGLE_STEP), to_step.is_some());
    to_step
}

#[test]
fn a_return_begins_a_step_where_the_kernel_has_them_on() {
    const SS: u64 = 1 << 21;
    const EL1: u64 = 0b00101;
    let kernel = |control: u64| control & 1 << 13 != 0;
    for control in [0, 1, 1 << 13, 1 | 1 << 13] {
        for (lock, spsr) in [0, 1].into_iter().flat_map(|lock| {
            let all = [0, SS, EL1, EL1 | SS, EL1 | psr::D, EL1 | psr::D | SS];
            all.map(|spsr| (lock, spsr))
        }) {
            let mut fixture = Fixture::new();
            fixture.set(SysReg::OSLAR_EL1, lock);
            fixture.set(SysReg::MDSCR_EL1, control);
            assert_eq!(steps(&mut fixture), None, "PSTATE.D is set");
            fixture.set(SysReg::SPSR_EL1, spsr);
            assert_eq!(fixture.eret(), 0);
            let is_there = spsr & EL1 == 0 || kernel(control) && spsr & psr::D == 0;
            let on = lock == 0 && control & 1 != 0 && is_there;
            let expected = on.then_some(spsr & SS != 0);
            let what = format!("{control:#x}, {lock}, {spsr:#x}");
            assert_eq!(steps(&mut fixture), expected, "{what}");
            // Whatever comes first finds it as it was, and is not stepped itself.
            fixture.raise(Trap::Brk(0));
            let left = if on { spsr } else { spsr & !SS };
            assert_eq!(fixture.get(SysReg::SPSR_EL1), left, "{what}");
            assert_eq!(steps(&mut fixture), None);
            assert_eq!(pstate(&fixture.vcpu) & SS, 0);
        }
    }
}

#[test]
fn a_step_ends_in_its_own_exception_before_the_next_instruction() {
    let mut fixture = Fixture::new();
    fixture.set(SysReg::OSLAR_EL1, 0);
    fixture.set(SysReg::MDSCR_EL1, 1 | 1 << 13);
    fixture.drop_to_el0(0x1000, 1 << 21);
    has_stepped(&mut fixture.vcpu);
    assert_eq!(steps(&mut fixture), Some(false));
    fixture.vcpu.cpu.pc = 0x1004;
    // LDXR X0, [X1].
    assert_eq!(
        fixture.raise(Trap::Step(Some(0xc85f_7c20))),
        VECTORS + 0x400
    );
    assert_eq!(fixture.syndrome(), (0x32, 1 << 24 | 1 << 6 | 0x22));
    assert_eq!(fixture.get(SysReg::ELR_EL1), 0x1004);
    assert_eq!(fixture.get(SysReg::SPSR_EL1), 0);
    // In EL1, a NOP that nobody has seen.
    fixture.set(SysReg::SPSR_EL1, 1 << 21 | 0b00101);
    fixture.eret();
    has_stepped(&mut fixture.vcpu);
    assert_eq!(fixture.raise(Trap::Step(None)), VECTORS + 0x200);
    assert_eq!(fixture.syndrome(), (0x33, 0x22));
    // An `ERET` that is stepped itself leaves nothing to do where it leads.
    fixture.set(SysReg::SPSR_EL1, 1 << 21 | 0b00101);
    fixture.eret();
    fixture.set(SysReg::SPSR_EL1, 1 << 21);
    fixture.eret();
    assert_eq!(steps(&mut fixture), Some(false));
}

#[test]
fn a_kernel_that_masks_its_steps_takes_no_more_of_them() {
    let mut fixture = Fixture::new();
    fixture.set(SysReg::OSLAR_EL1, 0);
    fixture.set(SysReg::MDSCR_EL1, 1 | 1 << 13);
    fixture.set(SysReg::SPSR_EL1, 1 << 21 | 0b00101);
    fixture.eret();
    assert_eq!(steps(&mut fixture), Some(true));
    let _ = fixture.immediate(DAIF_SET.0, DAIF_SET.1, 8).unwrap();
    has_stepped(&mut fixture.vcpu);
    assert_eq!(steps(&mut fixture), None);
    fixture.drop_to_el0(0x1000, 1 << 21);
    assert_eq!(steps(&mut fixture), Some(true));
    fixture.raise(Trap::Brk(0));
    fixture.set(SysReg::MDSCR_EL1, 0);
    fixture.drop_to_el0(0x1000, 1 << 21);
    assert_eq!(steps(&mut fixture), None);
}

const BREAKPOINTS: [(SysReg, SysReg); 6] = [
    (SysReg::DBGBVR0_EL1, SysReg::DBGBCR0_EL1),
    (SysReg::DBGBVR1_EL1, SysReg::DBGBCR1_EL1),
    (SysReg::DBGBVR2_EL1, SysReg::DBGBCR2_EL1),
    (SysReg::DBGBVR3_EL1, SysReg::DBGBCR3_EL1),
    (SysReg::DBGBVR4_EL1, SysReg::DBGBCR4_EL1),
    (SysReg::DBGBVR5_EL1, SysReg::DBGBCR5_EL1),
];
const WATCHPOINTS: [(SysReg, SysReg); 4] = [
    (SysReg::DBGWVR0_EL1, SysReg::DBGWCR0_EL1),
    (SysReg::DBGWVR1_EL1, SysReg::DBGWCR1_EL1),
    (SysReg::DBGWVR2_EL1, SysReg::DBGWCR2_EL1),
    (SysReg::DBGWVR3_EL1, SysReg::DBGWCR3_EL1),
];
/// On, for EL0, as kernels have them.
const POINT: u64 = 0b101;

#[test]
fn a_program_has_breakpoints_and_watchpoints_where_all_three_registers_say_so() {
    for (_, control) in BREAKPOINTS.into_iter().chain(WATCHPOINTS) {
        for n in 0..32 {
            let [lock, enabled, on, el0, steps] = [0, 1, 2, 3, 4].map(|bit| n >> bit & 1);
            let mut fixture = Fixture::new();
            // In any order: here the last one makes the difference.
            fixture.set(control, on | 1 << 1 | el0 << 2);
            fixture.set(SysReg::MDSCR_EL1, enabled << 15 | steps);
            fixture.set(SysReg::OSLAR_EL1, lock);
            let points = |fixture: &mut Fixture| {
                to_step(&mut fixture.vcpu);
                fixture.vcpu.private.ctx.has(Ctx::POINTS)
            };
            assert!(!points(&mut fixture), "EL1 has none");
            fixture.vcpu.private.ready[0].returns = 8;
            fixture.drop_to_el0(0x1000, 0);
            let is_on = lock == 0 && enabled & on & el0 != 0;
            assert_eq!(fixture.vcpu.private.ctx.has(Ctx::POINTS), is_on, "{n:#b}");
            let goes_by_the_runtime = fixture.vcpu.private.ready[0] == state::Ready::NOT;
            assert!(goes_by_the_runtime || !is_on);
            assert_eq!(points(&mut fixture), is_on);
            fixture.raise(Trap::Brk(0));
            assert_eq!(fixture.get(SysReg::SPSR_EL1), 0);
            assert!(!points(&mut fixture));
            fixture.set(control, 0);
            fixture.drop_to_el0(0x1000, 0);
            assert!(!points(&mut fixture));
        }
    }
}

#[test]
fn a_breakpoint_is_an_address_of_48_bits_and_no_context() {
    let mut fixture = Fixture::new();
    fixture.set(SysReg::DBGBVR0_EL1, 0x1234_5678_9abc);
    fixture.set(SysReg::DBGBCR0_EL1, POINT | 0xf << 5);
    fixture.set(SysReg::DBGBVR5_EL1, 0x0001_ffff_8000_1000);
    fixture.set(SysReg::DBGBCR5_EL1, POINT | 0xf << 5);
    let high = 0xffff_ffff_8000_1000;
    assert_eq!(
        breakpoints(&fixture.vcpu),
        [Some(0x1234_5678_9abc), None, None, None, None, Some(high)]
    );
    // One that is linked to a context, and one for EL1.
    fixture.set(SysReg::DBGBCR0_EL1, POINT | 0xf << 5 | 1 << 20);
    fixture.set(SysReg::DBGBCR5_EL1, 0b11 | 0xf << 5);
    assert_eq!(breakpoints(&fixture.vcpu), [None; 6]);
    fixture.drop_to_el0(0x1000, 0);
    assert_eq!(fixture.raise(Trap::Breakpoint), VECTORS + 0x400);
    assert_eq!(fixture.syndrome(), (0x30, 0x22));
    assert_eq!(fixture.get(SysReg::ELR_EL1), 0x1000);
}

#[test]
fn a_watchpoint_is_for_the_bytes_that_its_registers_name() {
    // The value, BAS and MASK, and which bytes those are.
    let cases = [
        (0x1000, 0xff, 0, Some((0x1000, 0x1007))),
        (0x1000, 0b0011_0000, 0, Some((0x1004, 0x1005))),
        (0x1004, 0b0000_1111, 0, Some((0x1004, 0x1007))),
        (0x1004, 0b1111_0010, 0, Some((0x1005, 0x1005))),
        (0x1004, 0b1111_0000, 0, None),
        (0x1000, 0, 0, None),
        (0x1000, 0xff, 3, Some((0x1000, 0x1007))),
        (0x5000, 0xff, 12, Some((0x5000, 0x5fff))),
        (0x8000_0000, 0xff, 31, Some((0x8000_0000, 0xffff_ffff))),
    ];
    for (value, select, mask, bytes) in cases {
        for access in 0..4 {
            let mut fixture = Fixture::new();
            // Each of them in turn.
            let number = (access as usize + mask as usize) % WATCHPOINTS.len();
            let (at, control) = WATCHPOINTS[number];
            fixture.set(at, value);
            fixture.set(control, POINT | access << 3 | select << 5 | mask << 24);
            let what = format!("{value:#x}, {select:#b}, {mask}, {access}");
            let mut all = watchpoints(&fixture.vcpu);
            let first = all[number].take();
            assert_eq!(all, [const { None }; 4]);
            let expected = bytes.map(|(first, last)| Watchpoint {
                bytes: first..=last,
                loads: access & 1 != 0,
                stores: access & 2 != 0,
            });
            assert_eq!(first, expected, "{what}");
            let Some((first, last)) = bytes else {
                continue;
            };
            for write in [false, true] {
                let is_for = access >> u32::from(write) & 1 != 0;
                let meets = |va, len| watched(&fixture.vcpu, va, len, write);
                let met = is_for.then_some(0);
                assert_eq!(meets(first, 1), met, "{what}");
                assert_eq!(meets(last, 16), met, "{what}");
                assert_eq!(meets(first - 7, 8).is_some(), is_for, "{what}");
                assert_eq!(meets(first - 8, 8), None, "{what}");
                assert_eq!(meets(last + 1, 8), None, "{what}");
            }
        }
    }
}

#[test]
fn an_access_tells_the_block_where_it_met_a_watchpoint() {
    let mut fixture = Fixture::new();
    let [(at, control), .., (other, its)] = WATCHPOINTS;
    fixture.set(at, 0x1048);
    fixture.set(control, POINT | 0b10 << 3 | 0xff << 5);
    fixture.set(other, 0x1030);
    fixture.set(its, POINT | 0b01 << 3 | 0xff << 5);
    let meets = |va, len, write| watched(&fixture.vcpu, va, len, write);
    assert_eq!(meets(0x1038, 32, true), Some(8));
    assert_eq!(meets(0x1040, 16, true), Some(0));
    assert_eq!(meets(0x1020, 32, false), Some(0));
    assert_eq!(meets(0x1038, 32, false), None);
    fixture.drop_to_el0(0x2000, 1 << 28);
    let trap = |va, write| Trap::Watchpoint { va, write };
    assert_eq!(fixture.raise(trap(0x1040, true)), VECTORS + 0x400);
    assert_eq!(fixture.syndrome(), (0x34, 1 << 6 | 0x22));
    assert_eq!(fixture.get(SysReg::FAR_EL1), 0x1040);
    assert_eq!(fixture.get(SysReg::ELR_EL1), 0x2000);
    assert_eq!(fixture.get(SysReg::SPSR_EL1), 1 << 28);
    fixture.eret();
    fixture.raise(trap(0x1020, false));
    assert_eq!(fixture.syndrome(), (0x34, 0x22));
}

#[test]
fn the_vector_goes_by_the_level_and_its_stack_pointer() {
    let mut fixture = Fixture::new();
    fixture.vcpu.cpu.pc = 0x5000;
    assert_eq!(fixture.raise(Trap::Brk(1)), VECTORS + 0x200);
    assert_eq!(fixture.get(SysReg::ESR_EL1), 0xf200_0001);
    assert_eq!(fixture.get(SysReg::SPSR_EL1) & 0x1f, 0b00101);
    let _ = fixture.immediate(SPSEL.0, SPSEL.1, 0).unwrap();
    assert_eq!(fixture.raise(Trap::Brk(1)), VECTORS);
    assert_eq!(fixture.get(SysReg::SPSR_EL1) & 0x1f, 0b00100);
    assert_eq!(fixture.get(SysReg::SPSEL), 1);
    fixture.drop_to_el0(0x1000, 0);
    assert_eq!(fixture.raise(Trap::Brk(1)), VECTORS + 0x400);
    assert_eq!(fixture.get(SysReg::SPSR_EL1) & 0x1f, 0);
}

#[test]
fn an_exception_saves_all_of_pstate_and_changes_what_the_manual_says() {
    let all = 0xf << 28 | psr::DIT | psr::UAO | psr::PAN | psr::SSBS | psr::DAIF;
    for (span, dssbs) in [(false, false), (true, false), (false, true), (true, true)] {
        for saved in [
            0,
            all,
            psr::DIT,
            psr::UAO,
            psr::PAN,
            psr::SSBS,
            psr::I,
            1 << 29,
        ] {
            let mut fixture = Fixture::new();
            let sctlr = u64::from(span) << 23 | u64::from(dssbs) << 44;
            fixture.set(SysReg::SCTLR_EL1, sctlr);
            fixture.drop_to_el0(0x1000, saved);
            fixture.raise(Trap::Brk(0));
            assert_eq!(fixture.get(SysReg::SPSR_EL1), saved);
            assert_eq!(fixture.get(SysReg::DAIF), 0xf << 6);
            assert_eq!(fixture.get(SysReg::UAO), 0);
            assert_eq!(fixture.get(SysReg::DIT), saved & psr::DIT, "DIT stays");
            assert_eq!(fixture.get(SysReg::SSBS) != 0, dssbs);
            let pan = !span || saved & psr::PAN != 0;
            assert_eq!(fixture.vcpu.private.pan, u64::from(pan), "span {span}");
        }
    }
}

#[test]
fn aborts_have_a_class_for_each_level_and_the_address() {
    let va = 0x1234_5678;
    let permission = Fault {
        reason: Reason::Permission,
        level: 3,
    };
    for (trap, class, iss, far) in [
        (Trap::Fetch(FAULT.status()), 0x20, 0x06, 0x1000),
        (
            Trap::Data {
                va,
                write: false,
                fault: FAULT,
            },
            0x24,
            0x06,
            va,
        ),
        (
            Trap::Data {
                va,
                write: true,
                fault: permission,
            },
            0x24,
            0x4f,
            va,
        ),
        (Trap::Maintenance { va, fault: FAULT }, 0x24, 0x146, va),
        (Trap::Unaligned { va, write: true }, 0x24, 0x61, va),
        (Trap::External { va, write: false }, 0x24, 0x10, va),
    ] {
        let mut fixture = Fixture::new();
        fixture.vcpu.cpu.pc = 0x1000;
        fixture.raise(trap);
        assert_eq!(fixture.syndrome(), (class + 1, iss), "{trap:?} at EL1");
        assert_eq!(fixture.get(SysReg::ELR_EL1), 0x1000);
        fixture.drop_to_el0(0x1000, 0);
        fixture.raise(trap);
        assert_eq!(fixture.syndrome(), (class, iss), "{trap:?} at EL0");
        assert_eq!(fixture.get(SysReg::FAR_EL1), far);
        assert_eq!(fixture.get(SysReg::ELR_EL1), 0x1000);
    }
}

#[test]
fn an_exception_without_an_address_leaves_far_alone() {
    let mut fixture = Fixture::new();
    fixture.set(SysReg::FAR_EL1, 77);
    for trap in [
        Trap::Svc(0),
        Trap::Brk(0),
        Trap::Undefined(0),
        Trap::MisalignedSp,
    ] {
        fixture.raise(trap);
        assert_eq!(fixture.get(SysReg::FAR_EL1), 77, "{trap:?}");
    }
    assert_eq!(fixture.syndrome(), (0x26, 0));
    fixture.vcpu.cpu.pc = 0x1002;
    fixture.raise(Trap::MisalignedPc);
    assert_eq!(fixture.syndrome(), (0x22, 0));
    assert_eq!(fixture.get(SysReg::FAR_EL1), 0x1002);
}

#[test]
fn a_return_takes_the_whole_state_and_opens_the_exclusive_monitor() {
    let mut fixture = Fixture::new();
    fixture.vcpu.cpu.excl_addr = 0x8000;
    let state = 0xa000_0000 | psr::DIT | psr::PAN | psr::SSBS | psr::I | 0b00101;
    fixture.set(SysReg::SPSR_EL1, state);
    fixture.set(SysReg::ELR_EL1, 0x2000);
    assert_eq!(fixture.eret(), 0x2000);
    assert_eq!(fixture.vcpu.cpu.excl_addr, u64::MAX);
    assert_eq!(fixture.vcpu.private.pan, 1);
    assert_eq!(fixture.get(SysReg::NZCV), 0xa000_0000);
    assert_eq!(fixture.get(SysReg::DAIF), psr::I);
    // Another exception finds the same again.
    fixture.raise(Trap::Brk(0));
    assert_eq!(fixture.get(SysReg::SPSR_EL1), state);
}

#[test]
fn a_return_to_what_does_not_exist_is_an_exception_at_the_new_address() {
    // AArch32, EL2, EL3, EL0 with the stack pointer of another level, and a reserved bit.
    for mode in [
        0b1_0000, 0b0_1000, 0b0_1001, 0b0_1101, 0b0_0001, 0b0_0110, 0b0_0010,
    ] {
        for own in [0, 1] {
            let mut fixture = Fixture::new();
            fixture.set(SysReg::SPSEL, own);
            fixture.set(SysReg::SPSR_EL1, 0x8000_0000 | mode);
            fixture.set(SysReg::ELR_EL1, 0x2000);
            let vector = VECTORS + 0x200 * own;
            assert_eq!(fixture.eret(), vector, "{mode:#b}");
            assert_eq!(fixture.syndrome(), (0x0e, 0));
            assert_eq!(fixture.get(SysReg::ELR_EL1), 0x2000);
            // The level and the stack pointer from before, the flags from SPSR_EL1, and IL.
            let saved = fixture.get(SysReg::SPSR_EL1);
            assert_eq!(saved, 0x8000_0000 | psr::IL | 0b00100 | own);
            // The handler itself runs in a legal state.
            fixture.raise(Trap::Brk(0));
            assert_eq!(fixture.get(SysReg::SPSR_EL1) & psr::IL, 0);
        }
    }
}

#[test]
fn a_legal_return_into_the_illegal_state_ends_the_same_way() {
    let mut fixture = Fixture::new();
    fixture.set(SysReg::SPSR_EL1, psr::IL);
    fixture.set(SysReg::ELR_EL1, 0x2000);
    assert_eq!(fixture.eret(), VECTORS + 0x400);
    assert_eq!(fixture.syndrome(), (0x0e, 0));
    assert_eq!(fixture.get(SysReg::SPSR_EL1), psr::IL);
    // A misaligned address comes first, and then one without an instruction.
    fixture.set(SysReg::ELR_EL1, 0x2002);
    assert_eq!(fixture.eret(), VECTORS + 0x400);
    assert_eq!(fixture.syndrome(), (0x22, 0));
    fixture.set(SysReg::ELR_EL1, 0x3000);
    let missing = |vcpu: &Vcpu, pc| {
        assert_eq!((at_el1(vcpu), pc), (false, 0x3000));
        Err(7)
    };
    assert_eq!(eret(&mut fixture.vcpu, missing), VECTORS + 0x400);
    assert_eq!(fixture.syndrome(), (0x20, 7));
    assert_eq!(fixture.get(SysReg::FAR_EL1), 0x3000);
    assert_eq!(fixture.get(SysReg::SPSR_EL1), psr::IL);
}

/// Whatever is at the address, a legal return goes there, and the runtime finds out.
#[test]
fn a_legal_return_asks_for_no_instruction() {
    let mut fixture = Fixture::new();
    fixture.set(SysReg::SPSR_EL1, 0);
    fixture.set(SysReg::ELR_EL1, 0x2000);
    assert_eq!(eret(&mut fixture.vcpu, |_, _| Err(7)), 0x2000);
}

#[test]
fn whoever_asks_first_knows_which_return_needs_the_fetch() {
    for spsr in (0..32).flat_map(|mode| [mode, mode | psr::IL, mode | psr::NZCV | psr::PAN]) {
        let mut fixture = Fixture::new();
        fixture.set(SysReg::SPSR_EL1, spsr);
        fixture.set(SysReg::ELR_EL1, 0x2000);
        let returns = returns(&fixture.vcpu);
        let mut asked = false;
        eret(&mut fixture.vcpu, |_, _| {
            asked = true;
            Ok(())
        });
        assert_eq!(returns, !asked, "{spsr:#x}");
    }
}

#[test]
fn a_return_of_a_program_is_undefined() {
    let mut fixture = Fixture::new();
    fixture.drop_to_el0(0x1000, 0);
    assert!(!returns(&fixture.vcpu));
    assert_eq!(fixture.eret(), VECTORS + 0x400);
    assert_eq!(fixture.syndrome(), (0, 0));
}

#[test]
fn a_return_drops_the_tag_where_code_can_have_one() {
    const TBI0: u64 = 1 << 37;
    const TBI1: u64 = 1 << 38;
    const TBID0: u64 = 1 << 51;
    const TBID1: u64 = 1 << 52;
    let low = 0x5b00_0000_0000_1000;
    let high = 0x5aff_8000_0000_1000;
    for (tcr, elr, pc) in [
        (0, low, low),
        (TBI0, low, 0x1000),
        (TBI0 | TBID0, low, low),
        (TBI1, low, low),
        (TBI1, high, 0xffff_8000_0000_1000),
        (TBI1 | TBID0, high, 0xffff_8000_0000_1000),
        (TBI1 | TBID1, high, high),
        (TBI0, high, high),
    ] {
        let mut fixture = Fixture::new();
        fixture.set(SysReg::TCR_EL1, tcr);
        fixture.set(SysReg::ELR_EL1, elr);
        fixture.set(SysReg::SPSR_EL1, 0b00101);
        assert_eq!(fixture.eret(), pc, "{tcr:#x} {elr:#x}");
    }
}

// ------------------------------------------------------------------ what programs may do

const UMA: u64 = 1 << 9;
const DZE: u64 = 1 << 14;
const UCT: u64 = 1 << 15;
const NTWI: u64 = 1 << 16;
const NTWE: u64 = 1 << 18;
const UCI: u64 = 1 << 26;

#[test]
fn a_program_reaches_a_register_only_as_the_kernel_allows() {
    let gates = [
        (SysReg::CTR_EL0, SysReg::SCTLR_EL1, UCT),
        (SysReg::DAIF, SysReg::SCTLR_EL1, UMA),
        (SysReg::CNTPCT_EL0, SysReg::CNTKCTL_EL1, 1),
        (SysReg::CNTVCT_EL0, SysReg::CNTKCTL_EL1, 2),
        (SysReg::CNTFRQ_EL0, SysReg::CNTKCTL_EL1, 1),
        (SysReg::CNTFRQ_EL0, SysReg::CNTKCTL_EL1, 2),
        (SysReg::CNTV_CTL_EL0, SysReg::CNTKCTL_EL1, 1 << 8),
        (SysReg::CNTV_CVAL_EL0, SysReg::CNTKCTL_EL1, 1 << 8),
        (SysReg::CNTP_TVAL_EL0, SysReg::CNTKCTL_EL1, 1 << 9),
    ];
    for (register, control, bit) in gates {
        for open in [false, true] {
            let mut fixture = Fixture::new();
            fixture.set(control, if open { bit } else { !bit & 0x7ff_ffff });
            // The two bits for CNTFRQ_EL0 are as good as each other.
            if register == SysReg::CNTFRQ_EL0 && !open {
                fixture.set(control, 0);
            }
            fixture.drop_to_el0(0x1000, 0);
            let answer = fixture.read(register);
            assert_eq!(answer.err(), (!open).then_some(Why::Trapped), "{register}");
            if !open {
                fixture.raise(Trap::Undefined(word(register, true, 3)));
                assert_eq!(fixture.syndrome().0, 0x18, "{register}");
            }
        }
    }
}

#[test]
fn a_program_reaches_no_register_of_the_kernel() {
    let mut fixture = Fixture::new();
    // All that a kernel can open.
    fixture.set(SysReg::SCTLR_EL1, u64::MAX);
    fixture.set(SysReg::CNTKCTL_EL1, 0x3ff);
    fixture.drop_to_el0(0x1000, 0);
    for register in all_numbers().filter(|register| register.op1() != 3) {
        assert!(fixture.read(register).is_err(), "{register}");
        assert!(fixture.write(register, 0).is_err(), "{register}");
    }
    assert_eq!(fixture.write(SysReg::TPIDRRO_EL0, 0), Err(Why::Level));
    assert_eq!(fixture.write(SysReg::TPIDR_EL0, 5), Ok(Effect::Nothing));
    assert!(fixture.read(SysReg::TPIDRRO_EL0).is_ok());
    for (op1, op2) in [UAO, PAN, SPSEL] {
        assert_eq!(fixture.immediate(op1, op2, 1), Err(Why::Level));
    }
    for (op1, op2) in [SSBS, DIT, DAIF_SET, DAIF_CLR] {
        assert_eq!(fixture.immediate(op1, op2, 1), Ok(Effect::Nothing));
    }
}

/// Those a program may use at all, and whether the kernel can keep it from them.
#[test]
fn a_program_reaches_these_registers_and_no_others() {
    let free = [
        SysReg::DCZID_EL0,
        SysReg::NZCV,
        SysReg::DIT,
        SysReg::SSBS,
        SysReg::FPCR,
        SysReg::FPSR,
        SysReg::TPIDR_EL0,
        SysReg::TPIDRRO_EL0,
    ];
    let gated = [
        SysReg::MDCCSR_EL0,
        SysReg::DBGDTR_EL0,
        SysReg::DBGDTRRX_EL0,
        SysReg::CTR_EL0,
        SysReg::DAIF,
        SysReg::CNTFRQ_EL0,
        SysReg::CNTPCT_EL0,
        SysReg::CNTVCT_EL0,
        SysReg::CNTP_TVAL_EL0,
        SysReg::CNTP_CTL_EL0,
        SysReg::CNTP_CVAL_EL0,
        SysReg::CNTV_TVAL_EL0,
        SysReg::CNTV_CTL_EL0,
        SysReg::CNTV_CVAL_EL0,
    ];
    for open in [false, true] {
        let mut fixture = Fixture::new();
        fixture.set(SysReg::SCTLR_EL1, if open { u64::MAX } else { 0 });
        fixture.set(SysReg::CNTKCTL_EL1, if open { 0x303 } else { 0 });
        // TDCC closes, where the others open.
        fixture.set(SysReg::MDSCR_EL1, if open { 0 } else { 1 << 12 });
        fixture.drop_to_el0(0x1000, 0);
        for register in all_numbers() {
            let expected = if free.contains(&register) || open && gated.contains(&register) {
                None
            } else if gated.contains(&register) {
                Some(Why::Trapped)
            } else {
                Some(Why::Level)
            };
            let why = fixture.read(register).err();
            let why = why.map(|why| if why == Why::Trapped { why } else { Why::Level });
            assert_eq!(why, expected, "{register}, open: {open}");
        }
    }
}

#[test]
fn the_syndrome_of_a_trapped_register_names_it() {
    let mut fixture = Fixture::new();
    fixture.drop_to_el0(0x1000, 0);
    // mrs x5, ctr_el0: S3_3_c0_c0_1.
    fixture.raise(Trap::Undefined(word(SysReg::CTR_EL0, true, 5)));
    let iss = 3 << 20 | 1 << 17 | 3 << 14 | 5 << 5 | 1;
    assert_eq!(fixture.syndrome(), (0x18, iss));
    // msr daif, x9: S3_3_c4_c2_1.
    fixture.drop_to_el0(0x1000, 0);
    fixture.raise(Trap::Undefined(word(SysReg::DAIF, false, 9)));
    let iss = 3 << 20 | 1 << 17 | 3 << 14 | 4 << 10 | 9 << 5 | 2 << 1;
    assert_eq!(fixture.syndrome(), (0x18, iss));
    // msr daifset, #2, with register 31 and op0 0.
    fixture.drop_to_el0(0x1000, 0);
    fixture.raise(Trap::Undefined(0xd503_42df));
    let iss = 6 << 17 | 3 << 14 | 4 << 10 | 31 << 5 | 2 << 1;
    assert_eq!(fixture.syndrome(), (0x18, iss));
}

#[test]
fn a_program_that_reads_an_identification_register_is_told_apart() {
    let mut fixture = Fixture::new();
    for register in [
        SysReg::MIDR_EL1,
        SysReg::ID_AA64ISAR0_EL1,
        SysReg::CLIDR_EL1,
        SysReg::new(3, 0, 0, 7, 7),
        SysReg::new(3, 1, 0, 7, 7),
    ] {
        fixture.drop_to_el0(0x1000, 0);
        fixture.raise(Trap::Undefined(word(register, true, 1)));
        assert_eq!(fixture.syndrome().0, 0x18, "{register}");
    }
    // Other registers of the kernel, and those that don't exist, are undefined.
    for register in [
        SysReg::VBAR_EL1,
        SysReg::TPIDR2_EL0,
        SysReg::new(3, 6, 15, 1, 5),
    ] {
        for read in [false, true] {
            fixture.drop_to_el0(0x1000, 0);
            fixture.raise(Trap::Undefined(word(register, read, 1)));
            assert_eq!(fixture.syndrome(), (0, 0), "{register}");
        }
    }
    // At EL1 there is nobody to tell.
    fixture.raise(Trap::Undefined(word(SysReg::new(3, 0, 0, 0, 1), true, 1)));
    assert_eq!(fixture.syndrome(), (0, 0));
}

#[test]
fn floating_point_while_it_is_off_has_its_own_class() {
    const FADD: u32 = 0x1e62_2820;
    const LDR_Q: u32 = 0x3dc0_0000;
    const ADD: u32 = 0x8b02_0020;
    const SVE: u32 = 0x0420_0000;
    let fpcr = word(SysReg::FPCR, true, 0);
    for (instruction, class) in [(FADD, 7), (LDR_Q, 7), (fpcr, 7), (ADD, 0), (SVE, 0), (0, 0)] {
        let mut fixture = Fixture::new();
        fixture.set(SysReg::CPACR_EL1, 0);
        fixture.raise(Trap::Undefined(instruction));
        let iss = if class == 7 { 0x1e0_0000 } else { 0 };
        assert_eq!(fixture.syndrome(), (class, iss), "{instruction:#x}");
        fixture.set(SysReg::CPACR_EL1, 3 << 20);
        fixture.raise(Trap::Undefined(instruction));
        assert_eq!(fixture.syndrome(), (0, 0), "{instruction:#x}");
    }
    let mut fixture = Fixture::new();
    fixture.raise(Trap::FloatTrapped);
    assert_eq!(fixture.get(SysReg::ESR_EL1), 0x1fe0_0000);
}

#[test]
fn a_program_waits_and_maintains_only_as_the_kernel_allows() {
    const WFE: u32 = 0xd503_205f;
    const WFI: u32 = 0xd503_207f;
    const YIELD: u32 = 0xd503_203f;
    let op = |op: SysOp, rt: u32| 0xd508_0000 | u32::from(op.0) << 5 | rt;
    let zva = op(SysOp::new(3, 7, 4, 1), 2);
    let ivau = op(SysOp::new(3, 7, 5, 1), 2);
    let cvau = op(SysOp::new(3, 7, 11, 1), 2);
    let civac = op(SysOp::new(3, 7, 14, 1), 2);
    for (instruction, bit, class) in [
        (WFI, NTWI, 1),
        (WFE, NTWE, 1),
        (zva, DZE, 0x18),
        (ivau, UCI, 0x18),
        (cvau, UCI, 0x18),
        (civac, UCI, 0x18),
    ] {
        let mut fixture = Fixture::new();
        fixture.set(SysReg::SCTLR_EL1, !bit & 0xffff_ffff);
        assert!(allows(&fixture.vcpu, instruction));
        fixture.drop_to_el0(0x1000, 0);
        assert!(!allows(&fixture.vcpu, instruction), "{instruction:#x}");
        fixture.raise(Trap::Undefined(instruction));
        assert_eq!(fixture.syndrome().0, class);
        if class == 1 {
            let wfe = u64::from(instruction == WFE);
            assert_eq!(fixture.syndrome().1, 0x1e0_0000 | wfe);
        }
        fixture.set(SysReg::SCTLR_EL1, bit);
        fixture.drop_to_el0(0x1000, 0);
        assert!(allows(&fixture.vcpu, instruction), "{instruction:#x}");
    }
    let mut fixture = Fixture::new();
    let tlbi = op(SysOp::new(0, 8, 7, 0), 31);
    let of_el2 = op(SysOp::new(4, 8, 7, 0), 31);
    assert!(allows(&fixture.vcpu, tlbi) && !allows(&fixture.vcpu, of_el2));
    fixture.set(SysReg::SCTLR_EL1, u64::MAX);
    fixture.drop_to_el0(0x1000, 0);
    // What is no maintenance is not for this to forbid.
    assert!(allows(&fixture.vcpu, 0x8b02_0020));
    assert!(allows(&fixture.vcpu, YIELD) && !allows(&fixture.vcpu, tlbi));
    fixture.raise(Trap::Undefined(tlbi));
    assert_eq!(fixture.syndrome(), (0, 0));
}

#[test]
fn a_program_is_told_whether_it_may_zero_blocks() {
    let mut fixture = Fixture::new();
    fixture.set(SysReg::SCTLR_EL1, 0);
    assert_eq!(fixture.get(SysReg::DCZID_EL0), 4);
    fixture.drop_to_el0(0x1000, 0);
    assert_eq!(fixture.get(SysReg::DCZID_EL0), 0x14);
    fixture.raise(Trap::Svc(0));
    fixture.set(SysReg::SCTLR_EL1, DZE);
    fixture.drop_to_el0(0x1000, 0);
    assert_eq!(fixture.get(SysReg::DCZID_EL0), 4);
    assert_eq!(4 << fixture.get(SysReg::DCZID_EL0), a64::ZVA_BYTES);
}

#[test]
fn the_caches_are_the_ones_that_clidr_tells_of() {
    let mut fixture = Fixture::new();
    for (selected, bytes) in [(0, 32 << 10), (1, 32 << 10), (2, 1 << 20)] {
        fixture.set(SysReg::CSSELR_EL1, selected);
        let ccsidr = fixture.get(SysReg::CCSIDR_EL1);
        let line = 16 << (ccsidr & 7);
        let ways = (ccsidr >> 3 & 0x3ff) + 1;
        let sets = (ccsidr >> 13 & 0x7fff) + 1;
        assert_eq!((line, line * ways * sets), (64, bytes));
    }
    assert_eq!(fixture.get(SysReg::CLIDR_EL1) & 0x1ff, 0b000_100_011);
}

// ------------------------------------------------------------------ AT

#[test]
fn an_address_translation_answers_in_par() {
    let mut fixture = Fixture::new();
    let mut leaf = Leaf {
        va: 0x4000,
        pa: 0x12_3400_0000,
        bits: 14,
        level: 3,
        allows: Attributes {
            user: false,
            write: true,
            run_user: false,
            run_kernel: false,
            global: true,
            device: false,
            memory: 0xff,
            shareability: 3,
        },
    };
    set_par(&mut fixture.vcpu, 0x7123, Ok(leaf));
    let par = fixture.get(SysReg::PAR_EL1);
    assert_eq!(par, 0xff00_0012_3400_3000 | 1 << 11 | 1 << 9 | 3 << 7);
    // Device memory is always shared by all.
    // Normal memory that nobody caches as well.
    for memory in [0, 4, 0xf, 0x44] {
        leaf.allows.memory = memory;
        set_par(&mut fixture.vcpu, 0x4000, Ok(leaf));
        let par = u64::from(memory) << 56 | 0x12_3400_0000 | 1 << 11 | 1 << 9 | 2 << 7;
        assert_eq!(fixture.get(SysReg::PAR_EL1), par);
    }
    set_par(&mut fixture.vcpu, 0x4000, Err(FAULT));
    assert_eq!(fixture.get(SysReg::PAR_EL1), 1 << 11 | 6 << 1 | 1);
}

#[test]
fn an_address_translation_minds_pan_only_where_it_says_so() {
    use crate::Access::*;
    let mut fixture = Fixture::new();
    fixture.vcpu.private.pan = 1;
    for (crm, op2, asked) in [
        (8, 0, (Read, false, false)),
        (8, 1, (Write, false, false)),
        (8, 2, (Read, true, false)),
        (8, 3, (Write, true, false)),
        (9, 0, (Read, false, true)),
        (9, 1, (Write, false, true)),
    ] {
        assert_eq!(at(&fixture.vcpu, SysOp::new(0, 7, crm, op2)), Some(asked));
    }
    fixture.vcpu.private.pan = 0;
    assert_eq!(
        at(&fixture.vcpu, SysOp::new(0, 7, 9, 0)),
        Some((Read, false, false))
    );
    assert_eq!(at(&fixture.vcpu, SysOp::new(4, 7, 8, 0)), None);
}

// ------------------------------------------------------------------ interrupts and timers

#[test]
fn an_interrupt_is_taken_once_it_is_let_in() {
    for (group1, mask, vector) in [(true, 0b0010, 0x280), (false, 0b0001, 0x300)] {
        let mut fixture = Fixture::new();
        fixture.listen(timer::VIRTUAL, group1);
        fixture.set(SysReg::CNTV_CVAL_EL0, 900);
        fixture.set(SysReg::CNTV_CTL_EL0, 1);
        fixture.vcpu.cpu.pc = 0x5000;
        assert_eq!(fixture.interrupt(), None);
        // The other kind let in is not enough.
        let _ = fixture
            .immediate(DAIF_CLR.0, DAIF_CLR.1, mask ^ 0b0011)
            .unwrap();
        assert_eq!(fixture.interrupt(), None);
        let _ = fixture.immediate(DAIF_CLR.0, DAIF_CLR.1, mask).unwrap();
        assert!(due(&fixture.vcpu));
        assert_eq!(fixture.interrupt(), Some(VECTORS + vector));
        assert_eq!(fixture.get(SysReg::ELR_EL1), 0x5000);
        assert!(!due(&fixture.vcpu), "all is masked in the handler");
        let isr = if group1 { 1 << 7 } else { 1 << 6 };
        assert_eq!(fixture.get(SysReg::ISR_EL1), isr);
        let acknowledge = if group1 {
            SysReg::ICC_IAR1_EL1
        } else {
            SysReg::ICC_IAR0_EL1
        };
        assert_eq!(fixture.get(acknowledge), 27);
        assert_eq!(fixture.get(SysReg::ISR_EL1), 0);
    }
}

/// As macOS does it: the kernel runs on EL0's stack pointer, sets the virtual timer by its distance, and
/// takes it in group 0. The handler moves the timer on between the acknowledgement and the end.
#[test]
fn a_timer_in_group_0_interrupts_a_kernel_on_the_stack_pointer_of_el0() {
    let mut fixture = Fixture::new();
    fixture.vcpu.cpu.sp = 0x9000;
    fixture.set(SysReg::SP_EL0, 0x8000);
    fixture.listen(timer::VIRTUAL, false);
    fixture.set(SysReg::CNTV_CTL_EL0, 1);
    fixture.set(SysReg::SPSR_EL1, 0b0_0100);
    fixture.set(SysReg::ELR_EL1, 0x5000);
    assert_eq!(fixture.eret(), 0x5000);
    for round in 0..3 {
        assert_eq!(fixture.vcpu.cpu.sp, 0x8000);
        assert_eq!(fixture.get(SysReg::SPSEL), 0);
        fixture.set(SysReg::CNTV_TVAL_EL0, 100);
        assert_eq!(fixture.interrupt(), None);
        fixture.now += 100;
        assert_eq!(fixture.update(), None);
        assert_eq!(fixture.interrupt(), Some(VECTORS + 0x100), "{round}");
        assert_eq!(fixture.vcpu.cpu.sp, 0x9000);
        assert_eq!(fixture.get(SysReg::CNTV_CTL_EL0), 0b101);
        assert_eq!(fixture.get(SysReg::ICC_IAR0_EL1), 27);
        fixture.set(SysReg::CNTV_TVAL_EL0, 0x7fff_ffff);
        fixture.set(SysReg::ICC_EOIR0_EL1, 27);
        assert_eq!(fixture.get(SysReg::ISR_EL1), 0);
        assert_eq!(fixture.eret(), 0x5000);
        assert_eq!(fixture.interrupt(), None);
    }
}

/// The controller kicks nobody who has seen the interrupt already, be it in ISR_EL1.
#[test]
fn an_interrupt_seen_in_isr_is_taken_without_a_kick() {
    let mut fixture = Fixture::new();
    fixture.listen(timer::VIRTUAL, true);
    assert_eq!(fixture.interrupt(), None);
    fixture.vcpu.private.pending = 0;
    let _ = fixture.gic.set_ppi(0, timer::VIRTUAL, true);
    assert_eq!(fixture.get(SysReg::ISR_EL1), 1 << 7);
    assert_eq!(
        fixture.immediate(DAIF_CLR.0, DAIF_CLR.1, 0b0010),
        Ok(Effect::Nothing)
    );
    assert!(due(&fixture.vcpu));
}

#[test]
fn the_priority_mask_holds_an_interrupt_back() {
    let mut fixture = Fixture::new();
    fixture.listen(timer::VIRTUAL, true);
    fixture.set(SysReg::ICC_PMR_EL1, 0);
    fixture.set(SysReg::CNTV_CTL_EL0, 1);
    fixture.set(SysReg::DAIF, 0);
    assert_eq!(fixture.interrupt(), None);
    fixture.set(SysReg::ICC_PMR_EL1, 0xf0);
    assert_eq!(fixture.interrupt(), Some(VECTORS + 0x280));
}

#[test]
fn an_interrupt_that_goes_away_is_not_taken() {
    let mut fixture = Fixture::new();
    fixture.listen(timer::VIRTUAL, true);
    fixture.set(SysReg::CNTV_CTL_EL0, 1);
    fixture.set(SysReg::CNTV_CTL_EL0, 3);
    fixture.set(SysReg::DAIF, 0);
    assert_eq!(fixture.interrupt(), None);
    assert!(!due(&fixture.vcpu));
}

#[test]
fn a_masked_interrupt_ends_a_wait_and_stays() {
    let mut fixture = Fixture::new();
    fixture.listen(timer::PHYSICAL, true);
    fixture.set(SysReg::CNTP_CVAL_EL0, 1100);
    fixture.set(SysReg::CNTP_CTL_EL0, 1);
    assert!(!fixture.wakes());
    fixture.now = 1100;
    assert!(fixture.wakes());
    assert!(fixture.wakes(), "it still waits");
    fixture.set(SysReg::DAIF, 0);
    assert_eq!(fixture.interrupt(), Some(VECTORS + 0x280));
}

/// What a handler does, with [`quick`] and by the long way.
#[test]
fn a_handler_gets_the_same_from_the_quick_way_and_leaves_nothing_to_look_at() {
    const EACH: [(bool, u64, SysReg, SysReg); 2] = [
        (true, 0x280, SysReg::ICC_IAR1_EL1, SysReg::ICC_EOIR1_EL1),
        (false, 0x300, SysReg::ICC_IAR0_EL1, SysReg::ICC_EOIR0_EL1),
    ];
    for (group1, vector, acknowledge, end) in EACH {
        for quickly in [false, true] {
            let mut fixture = Fixture::new();
            let ask = |fixture: &mut Fixture, register, value| {
                if !quickly {
                    if register == acknowledge {
                        return fixture.get(register);
                    }
                    fixture.set(register, value);
                    return 0;
                }
                let done = quick(&mut fixture.vcpu, &fixture.gic, 0, register, value);
                let (read, kicks) = done.unwrap();
                assert_eq!(kicks, Kicks::NONE);
                read
            };
            fixture.listen(timer::VIRTUAL, group1);
            fixture.set(SysReg::CNTV_CTL_EL0, 1);
            fixture.set(SysReg::DAIF, 0);
            assert_eq!(fixture.interrupt(), Some(VECTORS + vector));
            assert_eq!(ask(&mut fixture, acknowledge, 0), 27);
            // The kernel may let others in now without a way out.
            assert_eq!(fixture.vcpu.private.pending, 0);
            assert_eq!(ask(&mut fixture, acknowledge, 0), 1023);
            // The line is high still, so it comes again.
            ask(&mut fixture, end, 27);
            assert_eq!(fixture.vcpu.private.pending, LOOK);
            assert_eq!(ask(&mut fixture, acknowledge, 0), 27);
            fixture.set(SysReg::CNTV_CTL_EL0, 0);
            ask(&mut fixture, end, 27);
            assert_eq!(fixture.vcpu.private.pending, 0);
            assert_eq!(ask(&mut fixture, acknowledge, 0), 1023);
        }
    }
}

#[test]
fn what_an_interrupt_may_follow_at_once_is_not_done_quickly() {
    let mut fixture = Fixture::new();
    let (end, send) = (SysReg::ICC_EOIR1_EL1, SysReg::ICC_SGI1R_EL1);
    let (own, others) = (3 << 24 | 0b01, 3 << 24 | 0b10);
    let done = |fixture: &mut Fixture, register, value| {
        quick(&mut fixture.vcpu, &fixture.gic, 0, register, value).is_some()
    };
    for (daif, masked) in [(0, false), (1 << 7, false), (1 << 6, false), (3 << 6, true)] {
        fixture.set(SysReg::DAIF, daif);
        assert_eq!(done(&mut fixture, end, 27), masked);
        assert_eq!(done(&mut fixture, send, own), masked);
        assert!(done(&mut fixture, send, others));
    }
    assert!(!done(&mut fixture, SysReg::ICC_PMR_EL1, 0));
    assert!(!is_quick(SysReg::ICC_PMR_EL1));
}

#[test]
fn an_interrupt_for_another_vcpu_is_passed_on() {
    let mut fixture = Fixture::new();
    fixture.listen(timer::VIRTUAL, true);
    // SGI 3, to this vCPU itself.
    let _ = fixture
        .gic
        .write(Frame::Redistributors, 0x1_0100, 4, 8)
        .unwrap();
    fixture.vcpu.private.pending = 0;
    let effect = fixture
        .write(SysReg::ICC_SGI1R_EL1, 3 << 24 | 0b01)
        .unwrap();
    assert_eq!(effect, Effect::Nothing);
    assert_eq!(fixture.vcpu.private.pending, LOOK);
    // Then to vCPU 1.
    let gic = &fixture.gic;
    for (offset, value) in [(0x2_0014, 0), (0x3_0080, 0xffff_ffff), (0x3_0100, 8)] {
        let _ = gic.write(Frame::Redistributors, offset, 4, value).unwrap();
    }
    let _ = gic.write_register(1, SysReg::ICC_PMR_EL1.0, 0xff).unwrap();
    let _ = gic.write_register(1, SysReg::ICC_IGRPEN1_EL1.0, 1).unwrap();
    let effect = fixture
        .write(SysReg::ICC_SGI1R_EL1, 3 << 24 | 0b10)
        .unwrap();
    assert_eq!(effect, Effect::Kicks(Kicks(0b10)));
}

#[test]
fn a_timer_counts_down_to_its_deadline() {
    let mut fixture = Fixture::new();
    for (value, control, deadline) in [
        (
            SysReg::CNTV_TVAL_EL0,
            SysReg::CNTV_CTL_EL0,
            SysReg::CNTV_CVAL_EL0,
        ),
        (
            SysReg::CNTP_TVAL_EL0,
            SysReg::CNTP_CTL_EL0,
            SysReg::CNTP_CVAL_EL0,
        ),
    ] {
        fixture.now = 1000;
        fixture.set(control, 1);
        assert_eq!(fixture.write(value, 500), Ok(Effect::Deadline(Some(1500))));
        let later = Effect::Deadline(Some(2500));
        assert_eq!(fixture.write(deadline, 2500), Ok(later));
        fixture.set(deadline, 1500);
        assert_eq!(fixture.get(deadline), 1500);
        fixture.now = 1499;
        assert_eq!((fixture.get(value), fixture.get(control)), (1, 1));
        assert_eq!(fixture.update(), Some(1500));
        fixture.now = 1500;
        assert_eq!((fixture.get(value), fixture.get(control)), (0, 0b101));
        assert_eq!(fixture.update(), None);
        fixture.now = 1501;
        assert_eq!(fixture.get(value), 0xffff_ffff, "32 bits, and zeros above");
        // A value with its top bit set is before now.
        fixture.set(value, 0xffff_ff9c);
        assert_eq!(fixture.get(deadline), 1401);
        // The one bit of the control register that says something is not written.
        fixture.set(control, 0b110);
        assert_eq!(fixture.get(control), 0b010);
        assert_eq!(fixture.get(SysReg::CNTVCT_EL0), 1501);
        assert_eq!(fixture.get(SysReg::CNTPCT_EL0), 1501);
        fixture.set(control, 0);
    }
}

#[test]
fn the_next_deadline_is_the_earlier_of_the_timers_that_can_interrupt() {
    let mut fixture = Fixture::new();
    fixture.set(SysReg::CNTV_CVAL_EL0, 3000);
    fixture.set(SysReg::CNTP_CVAL_EL0, 2000);
    assert_eq!(fixture.update(), None);
    let write = |fixture: &mut Fixture, register, value| fixture.write(register, value).unwrap();
    let deadline = |at| Effect::Deadline(Some(at));
    assert_eq!(write(&mut fixture, SysReg::CNTV_CTL_EL0, 1), deadline(3000));
    assert_eq!(write(&mut fixture, SysReg::CNTP_CTL_EL0, 1), deadline(2000));
    assert_eq!(write(&mut fixture, SysReg::CNTP_CTL_EL0, 3), deadline(3000));
    fixture.now = 2500;
    assert_eq!(write(&mut fixture, SysReg::CNTP_CTL_EL0, 1), deadline(3000));
    assert_eq!(
        write(&mut fixture, SysReg::CNTV_CVAL_EL0, u64::MAX),
        deadline(u64::MAX)
    );
}

/// So the host is asked for whatever has to happen before it looks at the timers anyway.
#[test]
fn units_put_the_virtual_timer_off_from_when_the_host_looks_unless_its_line_is_high() {
    let mut fixture = Fixture::new();
    let allowed = |fixture: &mut Fixture, from| {
        timer::allow(&mut fixture.vcpu, from);
        Place::TimerFrom.get(&fixture.vcpu)
    };
    assert_eq!(Place::TimerFrom.get(&fixture.vcpu), u64::MAX, "at a reset");
    fixture.set(SysReg::CNTV_CVAL_EL0, 3000);
    fixture.set(SysReg::CNTV_CTL_EL0, 1);
    assert_eq!(allowed(&mut fixture, Some(3000)), 3000);
    assert_eq!(allowed(&mut fixture, None), u64::MAX);
    // As a unit does it.
    Place::CntvCval.set(&mut fixture.vcpu, 4000);
    assert_eq!(timer::next(&fixture.vcpu), Some(4000));
    fixture.now = 3000;
    assert_eq!(fixture.update(), Some(4000));
    fixture.now = 5000;
    assert_eq!(timer::next(&fixture.vcpu), Some(4000), "it has come since");
    assert_eq!(fixture.update(), None);
    assert_eq!(allowed(&mut fixture, Some(6000)), u64::MAX);
    fixture.set(SysReg::CNTV_CVAL_EL0, 7000);
    assert_eq!(allowed(&mut fixture, Some(6000)), 6000);
}

#[test]
fn the_time_stamp_counter_reaches_a_count_just_when_it_is_said_to() {
    for (counter, tsc) in [
        (24_000_000, 2_994_375_000),
        (1_000_000_000, 3_800_000_000),
        (62_500_000, 62_500_000),
    ] {
        for offset in [0, 12_345, (-1_000_000_i64) as u64] {
            let mut vcpu = Box::new(Vcpu::RESET);
            vcpu.shown.cntvct_mul = timer::scale(counter, tsc) - u64::from(counter == tsc);
            vcpu.shown.cntvct_offset = offset;
            let shown = &vcpu.shown;
            let start = timer::count(shown, tsc);
            for ahead in [0, 1, 2, 1000, 24_000_000, 1 << 40] {
                let count = start + ahead;
                let at = timer::tsc(shown, count);
                assert!(timer::count(shown, at) >= count);
                assert!(at == 0 || (timer::count(shown, at - 1) as i64) < count as i64);
            }
            let second = timer::count(shown, 2 * tsc) - start;
            assert!(second.abs_diff(counter) <= 1 + counter / 1_000_000);
        }
    }
    let mut vcpu = Box::new(Vcpu::RESET);
    vcpu.shown.cntvct_mul = 1 << 30;
    vcpu.shown.cntvct_offset = 500;
    assert_eq!(timer::tsc(&vcpu.shown, 400), 0, "before the start");
    assert_eq!(timer::tsc(&vcpu.shown, u64::MAX), u64::MAX, "never");
    vcpu.shown.cntvct_mul = 0;
    assert_eq!(timer::tsc(&vcpu.shown, 600), u64::MAX, "it stands still");
}

// ------------------------------------------------------------------ start and PSCI

#[test]
fn a_vcpu_starts_at_el1_with_everything_masked_and_no_mmu() {
    let mut fixture = Fixture::new();
    fixture.vcpu.shown.cntvct_mul = 5;
    fixture.set(SysReg::TPIDR_EL1, 9);
    fixture.set(SysReg::TPIDRRO_EL0, 9);
    fixture.set(SysReg::PAN, 1 << 22);
    fixture.set(SysReg::TCR_EL1, 1 << 37);
    fixture.drop_to_el0(0x1000, 1 << 22);
    fixture.vcpu.cpu.sp = 99;
    fixture.vcpu.cpu.x[5] = 99;
    fixture.vcpu.private.pending = 0;
    fixture.reset(0x4000_0000, 7);
    let cpu = &fixture.vcpu.cpu;
    assert_eq!((cpu.pc, cpu.x[0], cpu.x[5], cpu.sp), (0x4000_0000, 7, 0, 0));
    assert_eq!(fixture.vcpu.shown.cntvct_mul, 5);
    let private = &fixture.vcpu.private;
    assert_eq!(private.ctx, Ctx::EL1.with(Ctx::FP_TRAPPED));
    assert_eq!((private.pan, private.pending), (0, LOOK));
    for register in [SysReg::TPIDR_EL1, SysReg::TPIDRRO_EL0, SysReg::SP_EL0] {
        assert_eq!(fixture.get(register), 0, "{register}");
    }
    assert_eq!(fixture.get(SysReg::SCTLR_EL1), SCTLR_RESET);
    assert_eq!(fixture.get(SysReg::DAIF), 0xf << 6);
    assert_eq!(fixture.get(SysReg::SPSEL), 1);
    assert_eq!(fixture.get(SysReg::OSLSR_EL1), 0b1010);
    fixture.set(SysReg::OSLAR_EL1, 0);
    assert_eq!(fixture.get(SysReg::OSLSR_EL1), 0b1000);
}

#[test]
fn a_vcpu_that_went_off_with_a_timer_waiting_comes_back_without_it() {
    let mut fixture = Fixture::new();
    fixture.listen(timer::VIRTUAL, true);
    fixture.set(SysReg::CNTV_CTL_EL0, 1);
    assert!(fixture.wakes());
    fixture.reset(0x4000_0000, 0);
    assert_eq!(fixture.get(SysReg::ICC_IGRPEN1_EL1), 0);
    fixture.listen(timer::VIRTUAL, true);
    assert!(!fixture.wakes());
    fixture.set(SysReg::CNTV_CTL_EL0, 1);
    assert!(fixture.wakes());
}

const NOT_SUPPORTED: u64 = -1i64 as u64;
const INVALID: u64 = -2i64 as u64;

fn call(fixture: &mut Fixture, power: &[Power], x: [u64; 4]) -> (Call, u64) {
    fixture.vcpu.cpu.x[..4].copy_from_slice(&x);
    let call = hvc(&mut fixture.vcpu, 0, Numbering::By16, power);
    assert_eq!(fixture.vcpu.cpu.x[1..4], x[1..]);
    (call, fixture.vcpu.cpu.x[0])
}

#[test]
fn a_vcpu_is_switched_on_once_and_off_again() {
    let mut fixture = Fixture::new();
    let power = [Power::new(true), Power::new(false)];
    const ON: u64 = 0xc400_0003;
    const INFO: u64 = 0xc400_0004;
    let entry = 0x4000_1000;
    assert_eq!(call(&mut fixture, &power, [INFO, 1, 0, 0]), (Call::Done, 1));
    assert_eq!(power[1].orders(), None);
    let on = [ON, 1, entry, 0xffff_0000_1234_5678];
    assert_eq!(call(&mut fixture, &power, on), (Call::Wake(1), 0));
    assert_eq!(call(&mut fixture, &power, [INFO, 1, 0, 0]), (Call::Done, 2));
    assert_eq!(call(&mut fixture, &power, on), (Call::Done, -5i64 as u64));
    assert_eq!(power[1].orders(), Some((entry, 0xffff_0000_1234_5678)));
    assert_eq!(power[1].orders(), None);
    assert_eq!(call(&mut fixture, &power, [INFO, 1, 0, 0]), (Call::Done, 0));
    assert_eq!(call(&mut fixture, &power, on), (Call::Done, -4i64 as u64));
    assert_eq!(
        call(&mut fixture, &power, [0x8400_0002, 0, 0, 0]).0,
        Call::Off
    );
    power[1].set_off();
    // The 32-bit form takes the low halves.
    let on = [0x8400_0003, 7 << 32 | 1, entry, 9 << 32 | 8];
    assert_eq!(call(&mut fixture, &power, on), (Call::Wake(1), 0));
    assert_eq!(power[1].orders(), Some((entry, 8)));
}

/// macOS goes by a description that numbers its CPUs in a row, and stops for good if one of them doesn't start.
#[test]
fn a_vcpu_over_16_starts_by_the_number_that_its_machine_gives_it() {
    let mut fixture = Fixture::new();
    for (numbering, right, wrong) in [
        (Numbering::By16, 0x101, 0x11),
        (Numbering::InARow, 0x11, 0x101),
    ] {
        let power = [const { Power::new(false) }; 18];
        let mut on = |cpu| {
            fixture.vcpu.cpu.x[..4].copy_from_slice(&[0xc400_0003, cpu, 0x1000, 7]);
            let call = hvc(&mut fixture.vcpu, 0, numbering, &power);
            (call, fixture.vcpu.cpu.x[0])
        };
        assert_eq!(on(wrong), (Call::NoCpu(wrong), INVALID));
        assert_eq!(on(right), (Call::Wake(17), 0));
        assert_eq!(power[17].orders(), Some((0x1000, 7)));
    }
}

/// On two real CPUs, if the host has them: one gives orders while the other looks for them all the time.
#[test]
fn a_vcpu_that_starts_has_all_of_its_orders() {
    let power = [Power::new(true), Power::new(false)];
    let (begun, is_over) = (Instant::now(), AtomicBool::new(false));
    let mut wrong = None;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut fixture = Fixture::new();
            for time in 1.. {
                let on = [0xc400_0003, 1, time * 4, !time];
                while call(&mut fixture, &power, on).1 != 0 {
                    if is_over.load(SeqCst) {
                        return;
                    }
                    std::thread::yield_now();
                }
            }
        });
        for time in 1..20_000 {
            let orders = loop {
                match power[1].orders() {
                    Some(orders) => break orders,
                    None => std::thread::yield_now(),
                }
            };
            if orders != (time * 4, !time) {
                wrong = Some((time, orders));
                break;
            }
            power[1].set_off();
            // Where others have the CPUs, each turn takes as long as they want.
            if begun.elapsed() > Duration::from_secs(1) {
                break;
            }
        }
        is_over.store(true, SeqCst);
    });
    assert_eq!(wrong, None);
}

#[test]
fn psci_refuses_what_does_not_exist() {
    let mut fixture = Fixture::new();
    let power = [Power::new(true), Power::new(false)];
    // Who calls vCPUs by other numbers than the machine is told of in the log.
    for cpu in [2, 1 << 32 | 1, 1 << 39 | 1, 1 << 8 | 1] {
        assert_eq!(
            call(&mut fixture, &power, [0xc400_0003, cpu, 0x1000, 0]),
            (Call::NoCpu(cpu), INVALID)
        );
    }
    for (x, answer) in [
        ([0xc400_0003, 1, 0x1002, 0], -9i64 as u64),
        ([0xc400_0004, 1, 1, 0], INVALID),
        ([0x8400_0000, 0, 0, 0], 0x1_0001),
        ([0x8000_0000, 0, 0, 0], 0x1_0001),
        ([0x8400_0006, 0, 0, 0], 2),
        ([0x8400_000a, 0xc400_0003, 0, 0], 0),
        ([0x8400_000a, 0xc400_000e, 0, 0], 0),
        ([0x8400_000a, 0x8000_0000, 0, 0], 0),
        ([0x8000_0001, 0x8000_0001, 0, 0], 0),
        ([0x8400_000a, 0x8400_000c, 0, 0], NOT_SUPPORTED),
        ([0x8000_0001, 0x8000_8000, 0, 0], NOT_SUPPORTED),
    ] {
        assert_eq!(
            call(&mut fixture, &power, x),
            (Call::Done, answer),
            "{x:x?}"
        );
    }
    // The first two have no 64-bit form. The last one is of a hypervisor's service, but not there.
    for function in [0xc400_0000, 0xc400_0008, 0x8400_000c, 0xc300_0004] {
        assert_eq!(
            call(&mut fixture, &power, [function, 0, 0, 0]),
            (Call::Unknown(function as u32), NOT_SUPPORTED)
        );
    }
    assert_eq!(power[1].orders(), None);
}

#[test]
fn a_kernel_that_asks_for_a_hypervisors_service_finds_the_two_calls_for_locks() {
    let mut fixture = Fixture::new();
    fixture.vcpu.cpu.x[..4].copy_from_slice(&[0x8300_ff01, 0, 0, 0]);
    assert_eq!(hvc(&mut fixture.vcpu, 0, Numbering::By16, &[]), Call::Done);
    // Its name, whose bytes the kernel reads from the last one to the first.
    let name = fixture.vcpu.cpu.x[..4].iter().rev();
    let name: Vec<u8> = name.flat_map(|x| (*x as u32).to_be_bytes()).collect();
    assert_eq!(
        name,
        0x3b87_8185_aa62_4e1f_9dc9_d679_9cbb_6ebb_u128.to_be_bytes()
    );
    for (x, answer) in [
        ([0x8300_feff, 0xc300_0005, 0, 0], (Call::Done, 0)),
        ([0x8300_feff, 0xc300_0006, 0, 0], (Call::Done, 0)),
        (
            [0x8300_feff, 0xc300_0004, 0, 0],
            (Call::NotOffered(0xc300_0004), NOT_SUPPORTED),
        ),
    ] {
        assert_eq!(call(&mut fixture, &[], x), answer, "{x:x?}");
    }
    let power = [Power::new(true), Power::new(true)];
    for (x, answer) in [
        ([0xc300_0005, 1, 0, 0], (Call::AwaitKick, 0)),
        ([0xc300_0006, 1, 0, 0], (Call::Kick(1), 0)),
        ([0xc300_0006, 2, 0, 0], (Call::Done, INVALID)),
    ] {
        assert_eq!(call(&mut fixture, &power, x), answer, "{x:x?}");
    }
}

/// A macOS kernel stops for good if one of these fails, and uses X1 to X3 behind them ([`call`] sees to
/// those).
#[test]
fn a_kernel_may_set_the_keys_of_signatures() {
    let mut fixture = Fixture::new();
    for number in [0, 2, 3, 4, 5, 6, 0xf0] {
        assert_eq!(
            call(&mut fixture, &[], [0xc100_0000 | number, 1, 2, 3]),
            (Call::Done, 0)
        );
    }
    // The one that asks for keys.
    fixture.vcpu.cpu.x[..5].copy_from_slice(&[0xc100_0001, 1, 2, 3, 4]);
    assert_eq!(hvc(&mut fixture.vcpu, 0, Numbering::By16, &[]), Call::Done);
    assert_eq!(fixture.vcpu.cpu.x[..5], [0, 0, 0, 0, 4]);
    for number in [7, 0xff] {
        let function = 0xc100_0000 | number;
        assert_eq!(
            call(&mut fixture, &[], [function, 1, 2, 3]),
            (Call::Unknown(function as u32), NOT_SUPPORTED)
        );
    }
}

#[test]
fn the_machine_sleeps_when_one_vcpu_alone_is_on() {
    const SUSPEND: u64 = 0xc400_000e;
    let mut fixture = Fixture::new();
    let power = [Power::new(true), Power::new(true), Power::new(false)];
    let (entry, context) = (0x4000_1004, 0xffff_0000_1234_5678);
    let x = [SUSPEND, entry, context, 0];
    let denied = (Call::Done, -3i64 as u64);
    assert_eq!(call(&mut fixture, &power, x), denied);
    power[1].set_off();
    let sleeps = |entry, context| (Call::SystemSuspend { entry, context }, 0);
    assert_eq!(call(&mut fixture, &power, x), sleeps(entry, context));
    assert_eq!(
        call(
            &mut fixture,
            &power,
            [SUSPEND & !(1 << 30), entry, context, 0]
        ),
        sleeps(entry, 0x1234_5678)
    );
    assert_eq!(
        call(&mut fixture, &power, [SUSPEND, entry + 1, 0, 0]),
        (Call::Done, -9i64 as u64)
    );
    // Whoever has been told to start is as good as on.
    let on = [0xc400_0003, 2, entry, 0];
    assert_eq!(call(&mut fixture, &power, on), (Call::Wake(2), 0));
    assert_eq!(call(&mut fixture, &power, x), denied);
}

#[test]
fn psci_stops_the_machine_or_the_vcpu() {
    let mut fixture = Fixture::new();
    let power = [Power::new(true)];
    for (function, what) in [
        (0x8400_0008, Call::SystemOff),
        (0x8400_0009, Call::SystemReset),
        (0xc400_0001, Call::Suspend),
        (0x8400_0001, Call::Suspend),
    ] {
        assert_eq!(call(&mut fixture, &power, [function, 0, 0, 0]), (what, 0));
    }
}

#[test]
fn a_program_and_another_immediate_get_an_undefined_instruction() {
    let mut fixture = Fixture::new();
    fixture.vcpu.cpu.pc = 0x3000;
    let undefined = Call::Goto(VECTORS + 0x200);
    assert_eq!(
        hvc(&mut fixture.vcpu, 1, Numbering::By16, &[Power::new(true)]),
        undefined
    );
    assert_eq!(fixture.syndrome(), (0, 0));
    assert_eq!(fixture.get(SysReg::ELR_EL1), 0x3000);
    fixture.drop_to_el0(0x1000, 0);
    let undefined = Call::Goto(VECTORS + 0x400);
    assert_eq!(
        hvc(&mut fixture.vcpu, 0, Numbering::By16, &[Power::new(true)]),
        undefined
    );
}

#[test]
fn what_is_refused_says_so_in_words() {
    let refused = Refused {
        register: SysReg::ZCR_EL1,
        write: true,
        why: Why::Missing,
    };
    assert_eq!(
        format!("{refused}"),
        "a write to ZCR_EL1, which this CPU doesn't have"
    );
}

/// A machine without PAN and UAO: their registers and fields are undefined, no exception sets PAN, and
/// no return brings either.
#[test]
fn a_feature_that_the_host_cannot_give_is_nowhere() {
    const AT_S1E1RP: u32 = 0xd508_7900;
    const AT_S1E1R: u32 = 0xd508_7800;
    const MSR_PAN: u32 = 0xd500_419f;
    let mut fixture = Fixture::new();
    assert!(allows(&fixture.vcpu, AT_S1E1RP));
    let absent = Absent {
        pan: true,
        uao: true,
        lse2: true,
        cryptography: false,
        halves: false,
    };
    let (vcpu, machine) = fixture.parts();
    let machine = Machine {
        identity: &Identity { absent, ..IDENTITY },
        ..machine
    };
    assert_eq!(reset(vcpu, &machine, 0x4000_0000, 0), Kicks::NONE);
    fixture.set(SysReg::VBAR_EL1, VECTORS);
    for register in [SysReg::PAN, SysReg::UAO] {
        assert_eq!(fixture.read(register), Err(Why::Missing));
        assert_eq!(fixture.write(register, 0), Err(Why::Missing));
    }
    for (op1, op2) in [PAN, UAO] {
        assert_eq!(fixture.immediate(op1, op2, 1), Err(Why::Missing));
    }
    assert!(!allows(&fixture.vcpu, AT_S1E1RP));
    assert!(allows(&fixture.vcpu, AT_S1E1R));
    // SPAN 0 asks for PAN in every exception.
    fixture.set(SysReg::SCTLR_EL1, SCTLR_RESET & !(1 << 23));
    raise(&mut fixture.vcpu, Trap::Undefined(MSR_PAN));
    assert_eq!(fixture.get(SysReg::ESR_EL1), 0x0200_0000);
    assert_eq!(fixture.vcpu.private.pan, 0);
    fixture.set(SysReg::SPSR_EL1, psr::PAN | psr::UAO | 0b0101);
    fixture.eret();
    raise(&mut fixture.vcpu, Trap::Svc(0));
    assert_eq!(fixture.get(SysReg::SPSR_EL1), 0b0101);
}
