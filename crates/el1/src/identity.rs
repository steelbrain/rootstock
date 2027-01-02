//! What the CPU says about itself, in one place: the identification registers, and with them which
//! instructions are defined.
//!
//! A feature is offered only if translated code and the monitor do it. So each claim obliges somebody:
//!
//! | Feature | What it obliges to |
//! |---|---|
//! | FEAT_FP16 | Half-precision arithmetic, scalar and vector, and FPCR.FZ16. Done everywhere, but on x86-64 only machines for macOS are told of it, and of FEAT_FHM: [`Absent::halves`] |
//! | FEAT_AES, FEAT_PMULL, FEAT_SHA1, FEAT_SHA256, FEAT_SHA512, FEAT_SHA3 | Their instructions |
//! | FEAT_CRC32 | Its instructions |
//! | FEAT_LSE | Atomics that are atomic between vCPUs, CASP included |
//! | FEAT_RDM, FEAT_DotProd, FEAT_I8MM, FEAT_BF16, FEAT_FHM, FEAT_FCMA, FEAT_JSCVT, FEAT_FRINTTS | Their instructions |
//! | FEAT_FlagM2 | CFINV, RMIF, SETF8 and SETF16, AXFLAG and XAFLAG |
//! | FEAT_TLBIRANGE | TLBI by range (RVAE1IS and so on) and the outer shareable forms |
//! | FEAT_PAuth | Its instructions. Signing gives the pointer and checking gives it back, so no pointer ever fails. PACGA computes something from its operands and leaves the key out: section 5 of docs/interfaces/translator.md. Which function that is, is our own to choose (GPI) |
//! | FEAT_LRCPC2 | LDAPR, LDAPUR and STLUR |
//! | FEAT_DPB2 | DC CVAP and DC CVADP, which do what DC CVAC does |
//! | FEAT_SB | SB: no load behind it is done speculatively |
//! | FEAT_DIT | PSTATE.DIT is kept. That no instruction's time depends on its data is not promised: x86 has no such mode in most CPUs, and translated code uses plain arithmetic either way |
//! | FEAT_SSBS2 | PSTATE.SSBS is kept. Nothing else happens: the host's rules hold |
//! | FEAT_CSV3 | A program cannot read the kernel's memory speculatively. Both are in one set of x86 tables, so it is true only on CPUs that don't have that fault (Meltdown): on any other the monitor says in its log that it is not. The claim keeps kernels from splitting their page tables, which would be slow here |
//! | FEAT_PAN2 | PSTATE.PAN as docs/interfaces/monitor.md says in section 8, and AT S1E1RP and S1E1WP |
//! | FEAT_HPDS | TCR_EL1.HPD0 and HPD1, in `mmu` |
//! | FEAT_UAO | While PSTATE.UAO is 1, LDTR and STTR access as EL1. No kernel sets it: [`unmet`](crate::unmet) tells of one that does |
//! | FEAT_LSE2 | Accesses of up to 16 bytes inside 16 aligned bytes are done at once (rule 9) |
//! | FEAT_IDST | A program that reads an identification register gets the exception for a trapped register, not the one for an undefined instruction |
//! | FEAT_E0PD | TCR_EL1.E0PD0 and E0PD1, in `mmu` |
//! | 16-bit ASIDs, 4 KiB and 16 KiB pages | `mmu` |
//! | GICv3 system registers | `gic` |
//!
//! Beside those: DC ZVA zeroes 64 bytes, a cache line has 64 bytes, code changes are seen by `ic`
//! (CTR_EL0.DIC is 0) without a `dc` before it (IDC is 1).
//!
//! **Not offered**: SVE, SME, the performance monitor, memory tagging, BTI, access and dirty flags set
//! by the CPU, 52-bit addresses, 64 KiB pages, RNDR, RAS, AArch32 at any level. Virtual addresses have
//! 47 bits, one fewer than these registers can say. `mmu` refuses a kernel that uses 48.
//!
//! **Beside an M3 under Apple's hypervisor**, whose registers `crates/bare` has recorded: ID_AA64ISAR0_EL1,
//! with all of cryptography and atomics, is the same. These fields are not:
//!
//! | Field | Here | There | Why |
//! |---|---|---|---|
//! | ISAR1.API | 1 | 4 | There a wrong signature is an exception; here none is wrong |
//! | ISAR1.SPECRES | 0 | 1 | Nothing does CFP RCTX and its like |
//! | ISAR2.RPRES, MMFR1.AFP | 0 | 1 | Apple's floating point for x86 programs, which is not done |
//! | PFR0.RAS, MMFR1.SpecSEI, MMFR2.IESB | 0 | 1 | There are no errors to report |
//! | PFR0.CSV2, PFR1.CSV2_frac | 0 | 1 | Not promised of every host |
//! | PFR1.BT | 0 | 1 | Branch targets are not checked, and nothing needs that |
//! | PFR1.SSBS | 2 | 0 | macOS sets the bit in either case |
//! | DFR0.CTX_CMPs, DFR0.DoubleLock | 0, 15 | 1, 0 | No breakpoint goes by a context (docs/differences.md, section 6), so there are as few that could as there may be. No OS double lock |
//! | MMFR0.ASIDBits | 2 | 0 | `mmu` has all 16 bits |
//! | MMFR0.ExS, MMFR1.LO, MMFR2.NV | 0, 0, 0 | 1, 1, 2 | No kernel that runs here uses them |
//! | MMFR1.HPDS, MMFR1.XNX | 1, 0 | 2, 1 | The rest is of EL2's tables |
//! | MMFR1.PAN | 2 | 3 | SCTLR_EL1.EPAN: x86 lets the kernel read pages that a program may only run |
//! | MMFR2.CnP, MMFR2.TTL | 0 | 1 | Hints to a TLB, of no use here |
//!
//! **MIDR_EL1** is the machine's to choose (`Boot::midr`); [`MIDR`] is what it is without a wish. Its implementer 0 is
//! the number Arm keeps for software. macOS 26 starts to its desktop on such a CPU. Linux names it by
//! its numbers, and applies none of the workarounds that it has for faults of particular chips.

use a64::{Need, SysReg};
use gic::Numbering;
use state::Vcpu;

use crate::place::Place;
use crate::shown::Shown;

/// PARange for 48 bits.
pub(crate) const PA_RANGE_WIDE: u64 = 5;

/// The parts of the identity that the machine decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The width of physical addresses, 32 to 48.
    pub pa_bits: u32,
    /// The machine is a wide one, and says 48 bits of physical address, whatever there is: Linux before 6.16 moves its map of all memory by a random
    /// part of what its half has beyond that width. It would lie anywhere, and with it the kernel's list of pages could come to the last TiB, where
    /// each access is done by hand.
    pub wide: bool,
    /// What CNTFRQ_EL0 reads.
    pub counter_hz: u64,
    /// MIDR_EL1: who made the CPU, and which it is.
    pub midr: u64,
    /// The bytes that one `IC IVAU` is for, as CTR_EL0.IminLine says: 64 to 2048, a power of two. Where each is a
    /// trap that drops a whole page, one with few of them is quicker, and whoever goes by 64 is right too.
    pub code_line: u32,
    pub absent: Absent,
    /// What MPIDR_EL1 shows of each vCPU. The interrupt controller has the same.
    pub numbering: Numbering,
    /// What the guest was shown before its machine was saved, if it goes on from there. It reads the same again, whatever there is here.
    pub before: Option<&'static Shown>,
}

/// The features among the claims that the host cannot keep. A guest there neither sees them nor gets
/// them. On x86-64 there is none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Absent {
    /// FEAT_PAN2.
    pub pan: bool,
    /// FEAT_UAO.
    pub uao: bool,
    /// FEAT_LSE2.
    pub lse2: bool,
    /// AES, PMULL and the SHA instructions. Where each would take a trap, the code that programs have for CPUs
    /// without them is far faster. Some look for them by trying one, so they are undefined as well. Those of FEAT_SHA3
    /// are only not told of: compilers write EOR3 by themselves in code for Apple's CPUs, which doesn't ask.
    pub cryptography: bool,
    /// FEAT_FP16 and FEAT_FHM, which are only not told of, for the guests that are better off so ([`Absent::of_slow_halves`]). Their instructions are
    /// defined all the same, as a program may use them without asking, or has asked before its machine was saved.
    pub halves: bool,
}

impl Absent {
    /// What a guest on x86-64 is not told of. Where the CPU has no arithmetic in half precision, each operation is one in single precision with a conversion
    /// before and behind it. A program that knows of none converts once, calculates in single precision, and is up to three times as fast.
    /// `needs_all`: macOS and the programs for it are made for CPUs that all have it, and don't ask.
    #[must_use]
    pub fn of_slow_halves(needs_all: bool) -> Absent {
        Absent {
            halves: !needs_all,
            ..Absent::default()
        }
    }

    /// The bits of [`Absent::pan`] and [`Absent::uao`] in `Place::Absent`.
    pub const PAN: u32 = 1 << 0;
    pub const UAO: u32 = 1 << 1;

    /// What a vCPU keeps of it, in `Place::Absent`. FEAT_LSE2 has no instruction or register.
    pub(crate) fn word(self) -> u64 {
        let [pan, uao] = [(self.pan, Absent::PAN), (self.uao, Absent::UAO)]
            .map(|(absent, bit)| if absent { u64::from(bit) } else { 0 });
        pan | uao
    }

    pub(crate) fn of(vcpu: &Vcpu) -> Absent {
        let word = Place::Absent.get(vcpu);
        let [pan, uao] = [Absent::PAN, Absent::UAO].map(|bit| word & u64::from(bit) != 0);
        Absent {
            pan,
            uao,
            ..Absent::default()
        }
    }

    fn has(self, claim: &Claim) -> bool {
        match (claim.register, claim.at) {
            (MMFR1, 20) => self.pan,
            (MMFR2, 4) => self.uao,
            (MMFR2, 32) => self.lse2,
            (ISAR0, 4 | 8 | 12) => self.cryptography,
            _ => false,
        }
    }

    /// Whether the registers leave this claim out.
    fn hides(self, claim: &Claim) -> bool {
        let is_untold = match (claim.register, claim.at) {
            (ISAR0, 32) => self.cryptography,
            (PFR0, 16 | 20) | (ISAR0, 48) => self.halves,
            _ => false,
        };
        is_untold || self.has(claim)
    }

    pub(crate) fn offers(self, need: Need) -> bool {
        let kept = |claim: &Claim| claim.needs.contains(&need) && !self.has(claim);
        need == Need::Base || CLAIMS.iter().any(kept)
    }
}

/// What `DC ZVA` zeroes, as DCZID_EL0 has it: 16 words.
pub const ZEROED: u64 = 4;

/// Implementer 0, part 0, and 15 for "the features are in the registers for them".
pub const MIDR: u64 = 0xf << 16;

struct Claim {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "for the test that the docs name every claim")
    )]
    name: &'static str,
    register: SysReg,
    /// The field's lowest bit.
    at: u32,
    value: u64,
    needs: &'static [Need],
}

const fn claim(
    name: &'static str,
    register: SysReg,
    at: u32,
    value: u64,
    needs: &'static [Need],
) -> Claim {
    Claim {
        name,
        register,
        at,
        value,
        needs,
    }
}

const PFR0: SysReg = SysReg::ID_AA64PFR0_EL1;
const PFR1: SysReg = SysReg::ID_AA64PFR1_EL1;
const ISAR0: SysReg = SysReg::ID_AA64ISAR0_EL1;
const ISAR1: SysReg = SysReg::ID_AA64ISAR1_EL1;
const MMFR0: SysReg = SysReg::ID_AA64MMFR0_EL1;
const MMFR1: SysReg = SysReg::ID_AA64MMFR1_EL1;
const MMFR2: SysReg = SysReg::ID_AA64MMFR2_EL1;
const DFR0: SysReg = SysReg::ID_AA64DFR0_EL1;

const CLAIMS: &[Claim] = &[
    claim("FEAT_FP16", PFR0, 16, 1, &[Need::Fp16]),
    claim("FEAT_FP16", PFR0, 20, 1, &[]),
    claim("GICv3 system registers", PFR0, 24, 1, &[]),
    claim("FEAT_DIT", PFR0, 48, 1, &[Need::Dit]),
    claim("FEAT_CSV3", PFR0, 60, 1, &[]),
    claim("FEAT_SSBS2", PFR1, 4, 2, &[Need::Ssbs]),
    claim("FEAT_PMULL", ISAR0, 4, 2, &[Need::Aes, Need::Pmull]),
    claim("FEAT_SHA1", ISAR0, 8, 1, &[Need::Sha1]),
    claim("FEAT_SHA512", ISAR0, 12, 2, &[Need::Sha256, Need::Sha512]),
    claim("FEAT_CRC32", ISAR0, 16, 1, &[Need::Crc32]),
    claim("FEAT_LSE", ISAR0, 20, 2, &[Need::Lse]),
    claim("FEAT_RDM", ISAR0, 28, 1, &[Need::Rdm]),
    claim("FEAT_SHA3", ISAR0, 32, 1, &[Need::Sha3]),
    claim("FEAT_DotProd", ISAR0, 44, 1, &[Need::DotProd]),
    claim("FEAT_FHM", ISAR0, 48, 1, &[Need::Fhm]),
    claim("FEAT_FlagM2", ISAR0, 52, 2, &[Need::FlagM, Need::FlagM2]),
    claim("FEAT_TLBIRANGE", ISAR0, 56, 2, &[]),
    claim("FEAT_DPB2", ISAR1, 0, 2, &[]),
    claim("FEAT_PAuth", ISAR1, 8, 1, &[Need::PAuth]),
    claim("FEAT_JSCVT", ISAR1, 12, 1, &[Need::Jscvt]),
    claim("FEAT_FCMA", ISAR1, 16, 1, &[Need::Fcma]),
    claim("FEAT_LRCPC2", ISAR1, 20, 2, &[Need::Lrcpc, Need::Lrcpc2]),
    claim("FEAT_PAuth", ISAR1, 28, 1, &[]),
    claim("FEAT_FRINTTS", ISAR1, 32, 1, &[Need::FrintTs]),
    claim("FEAT_SB", ISAR1, 36, 1, &[Need::Sb]),
    claim("FEAT_BF16", ISAR1, 44, 1, &[Need::Bf16]),
    claim("FEAT_I8MM", ISAR1, 52, 1, &[Need::I8mm]),
    claim("16-bit ASIDs", MMFR0, 4, 2, &[]),
    claim("4 KiB and 16 KiB pages", MMFR0, 20, 1, &[]),
    claim("FEAT_HPDS", MMFR1, 12, 1, &[]),
    claim("FEAT_PAN2", MMFR1, 20, 2, &[Need::Pan]),
    claim("FEAT_UAO", MMFR2, 4, 1, &[Need::Uao]),
    claim("FEAT_LSE2", MMFR2, 32, 1, &[]),
    claim("FEAT_IDST", MMFR2, 36, 1, &[]),
    claim("FEAT_E0PD", MMFR2, 60, 1, &[]),
];

/// CTR_EL0 but for IminLine: `ic` is needed for code to be seen, `dc` is not; lines of 64 bytes in all data.
const CTR: u64 = 1 << 31 | 1 << 28 | 4 << 24 | 4 << 20 | 4 << 16 | 3 << 14;
/// CLIDR_EL1: level 1 has caches for instructions and for data, level 2 has one for both, and nothing
/// need be cleaned to be seen by others.
const CLIDR: u64 = 2 << 24 | 0b100 << 3 | 0b011;

impl Identity {
    /// Whether an instruction that belongs to `need` is defined. If not, it is to end in
    /// [`crate::Trap::Undefined`], whoever could do it.
    #[must_use]
    pub fn offers(&self, need: Need) -> bool {
        self.absent.offers(need)
    }

    /// A register whose encoding is in the range that Arm keeps for identification; those of it that
    /// have no meaning read as zero. `None`: it is not one of them. `number` is the vCPU's.
    #[must_use]
    pub fn read(&self, register: SysReg, number: usize) -> Option<u64> {
        let known = self.known(register);
        if let Some(value) = known.or_else(|| self.particular(register, number)) {
            return Some(value);
        }
        // The range is op1 0, CRm 1 to 7. Its first half is about AArch32, which there is none of.
        let range = (register.op0(), register.op1(), register.crn()) == (3, 0, 0);
        (range && register.crm() != 0).then(|| {
            CLAIMS
                .iter()
                .filter(|claim| claim.register == register && !self.absent.hides(claim))
                .fold(self.basis(register), |value, claim| {
                    value | claim.value << claim.at
                })
        })
    }

    fn particular(&self, register: SysReg, number: usize) -> Option<u64> {
        Some(match register {
            SysReg::MIDR_EL1 => self.midr,
            // Affinity 3 is not in the low half, but no vCPU has one.
            SysReg::MPIDR_EL1 => 1 << 31 | u64::from(self.numbering.affinity(number)),
            SysReg::REVIDR_EL1 | SysReg::AIDR_EL1 => 0,
            SysReg::CTR_EL0 => CTR | u64::from(self.code_line.ilog2() - 2),
            SysReg::CLIDR_EL1 => CLIDR,
            SysReg::CNTFRQ_EL0 => self.counter_hz,
            _ => return None,
        })
    }

    /// The width of physical addresses that the guest is told.
    #[must_use]
    pub const fn told_bits(&self) -> u32 {
        if self.wide { 48 } else { self.pa_bits }
    }

    /// The same as ID_AA64MMFR0_EL1.PARange has it, rounded up to one that there is a number for.
    pub(crate) const fn pa_range(&self) -> u64 {
        match self.told_bits() {
            ..=32 => 0,
            33..=36 => 1,
            37..=40 => 2,
            41..=42 => 3,
            43..=44 => 4,
            _ => PA_RANGE_WIDE,
        }
    }

    /// The fields that are no feature, or that say other than by 0 that there is none.
    fn basis(&self, register: SysReg) -> u64 {
        match register {
            // EL0 and EL1 with AArch64 alone.
            PFR0 => 0x11,
            // No pages of 64 KiB.
            MMFR0 => 0xf << 24 | self.pa_range(),
            // Armv8's debug registers, six breakpoints and four watchpoints, as a Mac has; no OS double lock.
            DFR0 => 0xf << 36 | 3 << 20 | 5 << 12 | 6,
            _ => 0,
        }
    }
}

/// CCSIDR_EL1 for what CSSELR_EL1 selects. Sizes that are common, as programs only fit their work to
/// them: 32 KiB each at level 1, 1 MiB at level 2, 8 ways.
#[must_use]
pub fn cache(selected: u64) -> Option<u64> {
    let of = |sets: u64| (sets - 1) << 13 | (8 - 1) << 3 | 2;
    match selected {
        0 | 1 => Some(of(64)),
        2 => Some(of(2048)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    const IDENTITY: Identity = Identity {
        pa_bits: 40,
        wide: false,
        counter_hz: 24_000_000,
        midr: MIDR,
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

    #[test]
    fn the_docs_say_what_every_claim_obliges_to() {
        let docs = include_str!("identity.rs");
        let table = || docs.lines().filter(|line| line.starts_with("//! | "));
        for Claim { name, .. } in CLAIMS {
            assert!(table().any(|line| line.contains(name)), "{name}");
        }
    }

    #[test]
    fn no_field_is_claimed_twice() {
        for register in [PFR0, PFR1, ISAR0, ISAR1, MMFR0, MMFR1, MMFR2, DFR0] {
            let basis = IDENTITY.basis(register);
            let mut taken = 0;
            for claim in CLAIMS.iter().filter(|claim| claim.register == register) {
                let field = 0xf << claim.at;
                assert_eq!((taken | basis) & field, 0, "{}", claim.name);
                taken |= field;
            }
        }
    }

    /// The registers whole, so that a change to one is seen.
    #[test]
    fn the_registers_read_as_the_claims_say() {
        let read = |register| IDENTITY.read(register, 0).unwrap();
        assert_eq!(read(PFR0), 0x1001_0000_0111_0011);
        assert_eq!(read(PFR1), 0x20);
        assert_eq!(read(ISAR0), 0x0221_1001_1021_2120);
        assert_eq!(read(ISAR1), 0x0010_1011_1021_1102);
        assert_eq!(read(SysReg::ID_AA64ISAR2_EL1), 0);
        assert_eq!(read(MMFR0), 0x0f10_0022);
        assert_eq!(read(MMFR1), 0x0020_1000);
        assert_eq!(read(MMFR2), 0x1000_0011_0000_0010);
        assert_eq!(read(DFR0), 0xf0_0030_5006);
        assert_eq!(read(SysReg::CTR_EL0), 0x9444_c004);
        let long = Identity {
            code_line: 2048,
            ..IDENTITY
        };
        assert_eq!(long.read(SysReg::CTR_EL0, 0), Some(0x9444_c009));
        assert_eq!(read(SysReg::CLIDR_EL1), 0x0200_0023);
        assert_eq!(read(SysReg::MIDR_EL1), 0x000f_0000);
    }

    #[test]
    fn a_machine_can_leave_out_all_of_cryptography_and_nothing_else() {
        let absent = Absent {
            cryptography: true,
            ..Absent::default()
        };
        let slow = Identity { absent, ..IDENTITY };
        assert_eq!(slow.read(ISAR0, 0), Some(0x0221_1000_1021_0000));
        assert_eq!(slow.read(ISAR1, 0), IDENTITY.read(ISAR1, 0));
        assert!(slow.offers(Need::Crc32) && slow.offers(Need::Sha3));
        for need in [
            Need::Aes,
            Need::Pmull,
            Need::Sha1,
            Need::Sha256,
            Need::Sha512,
        ] {
            assert!(!slow.offers(need), "{need:?}");
        }
    }

    #[test]
    fn a_guest_that_is_not_told_of_half_precision_has_it_and_all_else_reads_the_same() {
        let untold = Identity {
            absent: Absent::of_slow_halves(false),
            ..IDENTITY
        };
        assert_eq!(untold.read(PFR0, 0), Some(0x1001_0000_0100_0011));
        assert_eq!(untold.read(ISAR0, 0), Some(0x0220_1001_1021_2120));
        for register in [PFR1, ISAR1, MMFR0, MMFR1, MMFR2, DFR0] {
            assert_eq!(untold.read(register, 0), IDENTITY.read(register, 0));
        }
        assert!(untold.offers(Need::Fp16) && untold.offers(Need::Fhm));
        assert_eq!(Absent::of_slow_halves(true), IDENTITY.absent);
    }

    /// Field by field, against the recording.
    #[test]
    fn the_docs_name_every_field_that_differs_from_apples_hypervisor() {
        const FIELDS: &[(&str, SysReg, &str)] = &[
            ("id_aa64pfr0_el1", PFR0, "28 PFR0.RAS, 56 PFR0.CSV2"),
            (
                "id_aa64pfr1_el1",
                PFR1,
                "0 PFR1.BT, 4 PFR1.SSBS, 32 PFR1.CSV2_frac",
            ),
            (
                "id_aa64dfr0_el1",
                DFR0,
                "28 DFR0.CTX_CMPs, 36 DFR0.DoubleLock",
            ),
            ("id_aa64isar0_el1", ISAR0, ""),
            ("id_aa64isar1_el1", ISAR1, "8 ISAR1.API, 40 ISAR1.SPECRES"),
            (
                "id_aa64isar2_el1",
                SysReg::ID_AA64ISAR2_EL1,
                "4 ISAR2.RPRES",
            ),
            ("id_aa64mmfr0_el1", MMFR0, "4 MMFR0.ASIDBits, 44 MMFR0.ExS"),
            (
                "id_aa64mmfr1_el1",
                MMFR1,
                "12 MMFR1.HPDS, 16 MMFR1.LO, 20 MMFR1.PAN, 24 MMFR1.SpecSEI, 28 MMFR1.XNX, 44 MMFR1.AFP",
            ),
            (
                "id_aa64mmfr2_el1",
                MMFR2,
                "0 MMFR2.CnP, 12 MMFR2.IESB, 24 MMFR2.NV, 48 MMFR2.TTL",
            ),
        ];
        let recorded = include_str!("../../bare/answers/registers.txt");
        let docs = include_str!("identity.rs");
        let table = docs.split("Beside an M3").nth(1).unwrap();
        let table = table.split("MIDR_EL1").next().unwrap();
        for &(name, register, named) in FIELDS {
            let start = std::format!("# {name} ");
            let line = recorded.lines().find_map(|line| line.strip_prefix(&start));
            let theirs = u64::from_str_radix(line.unwrap(), 16).unwrap();
            let differ = IDENTITY.read(register, 0).unwrap() ^ theirs;
            let fields = (0..64).step_by(4).filter(|at| differ >> at & 15 != 0);
            let named: std::vec::Vec<_> = named.split(", ").filter(|n| !n.is_empty()).collect();
            let at = named.iter().map(|n| n.split(' ').next().unwrap());
            let at: std::vec::Vec<u32> = at.map(|at| at.parse().unwrap()).collect();
            assert_eq!(fields.collect::<std::vec::Vec<_>>(), at, "{name}");
            for field in named {
                let field = field.split(' ').nth(1).unwrap();
                assert!(table.contains(field), "{field}");
            }
        }
    }

    #[test]
    fn what_the_host_cannot_give_is_missing_from_the_registers_and_nothing_else_is() {
        let of = |pan, uao, lse2| Identity {
            absent: Absent {
                pan,
                uao,
                lse2,
                cryptography: false,
                halves: false,
            },
            ..IDENTITY
        };
        for (identity, mmfr1, mmfr2, pan, uao) in [
            (
                of(true, false, false),
                0x1000,
                0x1000_0011_0000_0010,
                false,
                true,
            ),
            (
                of(false, true, false),
                0x0020_1000,
                0x1000_0011_0000_0000,
                true,
                false,
            ),
            (
                of(false, false, true),
                0x0020_1000,
                0x1000_0010_0000_0010,
                true,
                true,
            ),
        ] {
            assert_eq!(identity.read(MMFR1, 0), Some(mmfr1));
            assert_eq!(identity.read(MMFR2, 0), Some(mmfr2));
            assert_eq!(identity.read(MMFR0, 0), IDENTITY.read(MMFR0, 0));
            assert_eq!(identity.offers(Need::Pan), pan);
            assert_eq!(identity.offers(Need::Uao), uao);
            assert!(identity.offers(Need::Lse));
        }
    }

    #[test]
    fn a_number_without_a_meaning_reads_as_zero_in_the_range_and_is_nothing_outside() {
        assert_eq!(IDENTITY.read(SysReg::new(3, 0, 0, 7, 7), 0), Some(0));
        assert_eq!(IDENTITY.read(SysReg::ID_PFR0_EL1, 0), Some(0));
        assert_eq!(IDENTITY.read(SysReg::new(3, 0, 0, 0, 1), 0), None);
        assert_eq!(IDENTITY.read(SysReg::new(3, 0, 1, 1, 0), 0), None);
    }

    #[test]
    fn a_vcpu_has_the_affinity_that_the_interrupt_controller_calls_it_by() {
        for (numbering, last) in [
            (Numbering::By16, 0x8000_0102),
            (Numbering::InARow, 0x8000_0012),
        ] {
            let identity = Identity {
                numbering,
                ..IDENTITY
            };
            let read = |number| identity.read(SysReg::MPIDR_EL1, number);
            assert_eq!(read(0), Some(0x8000_0000));
            assert_eq!(read(5), Some(0x8000_0005));
            assert_eq!(read(18), Some(last));
            // MPIDR_EL1 has affinity 3 elsewhere than the interrupt controller.
            assert!((0..gic::MAX_CPUS).all(|cpu| numbering.affinity(cpu) < 1 << 24));
        }
    }

    #[test]
    fn the_width_of_physical_addresses_is_never_told_too_small() {
        for (bits, range) in [
            (32, 0),
            (36, 1),
            (39, 2),
            (40, 2),
            (41, 3),
            (44, 4),
            (48, 5),
        ] {
            let identity = Identity {
                pa_bits: bits,
                ..IDENTITY
            };
            assert_eq!(identity.read(MMFR0, 0).unwrap() & 15, range);
        }
    }

    /// Every extension the decoder knows is one we answer for, by a claim or here by name.
    #[test]
    fn what_is_not_offered_is_left_out_on_purpose() {
        use Need::*;
        let offered = [
            Base, Aes, Bf16, Crc32, DotProd, Fcma, Fhm, FlagM, FlagM2, Fp16, FrintTs, I8mm, Jscvt,
            Lrcpc, Lrcpc2, Lse, PAuth, Pan, Pmull, Rdm, Sb, Sha1, Sha256, Sha3, Sha512, Ssbs, Dit,
            Uao,
        ];
        let left_out = [
            Cssc,
            Hbc,
            Lor,
            Ls64,
            Ls64Accdata,
            Ls64V,
            Mte,
            Mte2,
            Nmi,
            Sm3,
            Sm4,
            WfxT,
            Xs,
            Sve,
            Sme,
            Amx,
        ];
        assert!(offered.into_iter().all(|need| IDENTITY.offers(need)));
        assert!(!left_out.into_iter().any(|need| IDENTITY.offers(need)));
        // The decoder's list ends with `Amx`.
        assert_eq!(offered.len() + left_out.len(), Amx as usize + 1);
    }
}
