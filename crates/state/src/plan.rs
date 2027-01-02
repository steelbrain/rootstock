//! Which host register holds which ARM register while translated code runs.

use unit::{Home, RegisterMap};

/// The host registers with a fixed task, by number.
pub mod host {
    /// The return stack: pairs of an ARM return address and its host code.
    pub const RETURNS: u8 = 4;
    /// `&Cpu` plus [`BIAS`](crate::BIAS).
    pub const STATE: u8 = 5;
    /// `rax`, `rcx` and `rdx`: free inside one ARM instruction.
    pub const SCRATCH: [u8; 3] = [0, 1, 2];
    /// Those that hold nothing where units meet: inside a unit, ARM registers of its choice.
    pub const OWN: [u8; 3] = [8, 9, 10];
    /// In a [wide](super::Plan::wide) machine, one of these: what is added to each address of the ARM system's.
    pub const ADDED: u8 = 10;
    /// There, in a unit of EL1 with `LDTR` or `STTR`, a second one: what is added to the addresses of those.
    pub const ADDED_FOR_USERS: u8 = 9;
}

/// What the host CPU has beyond the least that is asked: x86-64-v3, AES and PCLMULQDQ.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct Features(pub u64);

impl Features {
    /// 32 vector registers, and the instructions that every CPU with them has had since Ice Lake and
    /// Zen 4: AVX-512 F, CD, BW, DQ, VL, IFMA, VBMI, VBMI2, VNNI, BITALG and VPOPCNTDQ, with VAES,
    /// VPCLMULQDQ, GFNI and SHA. An older CPU goes without all of it.
    pub const AVX512: Features = Features(1 << 0);
    pub const SHA: Features = Features(1 << 1);
    pub const GFNI: Features = Features(1 << 2);
    /// AVX-VNNI-INT8: sums of products of bytes, signed or not, each side as it likes, on the first 16 registers.
    pub const DOT: Features = Features(1 << 3);
    /// SHA-512's instructions, on 256 bits of the first 16 registers.
    pub const SHA512: Features = Features(1 << 4);
    /// AVX-VNNI: AVX-512's sums of products of unsigned bytes and signed ones, on the first 16 registers.
    pub const VNNI: Features = Features(1 << 5);

    /// From EBX and ECX of CPUID's leaf 7, EAX and EDX of its subleaf 1, and the parts of the registers
    /// that can be used, as XCR0 has them.
    #[must_use]
    pub const fn of([ebx, ecx]: [u32; 2], [eax, edx]: [u32; 2], registers: u32) -> Features {
        const SHA: u32 = 1 << 29;
        const GFNI: u32 = 1 << 8;
        // F, DQ, IFMA, CD, BW, VL.
        const EBX: u32 = SHA | 1 << 16 | 1 << 17 | 1 << 21 | 1 << 28 | 1 << 30 | 1 << 31;
        // VBMI, VBMI2, VAES, VPCLMULQDQ, VNNI, BITALG, VPOPCNTDQ.
        const ECX: u32 = GFNI | 1 << 1 | 1 << 6 | 1 << 9 | 1 << 10 | 1 << 11 | 1 << 12 | 1 << 14;
        // The mask registers, and both halves of what AVX-512 adds to the vector registers.
        const REGISTERS: u32 = 0xe0;
        let mut all = Features(0);
        if ebx & SHA != 0 {
            all = all.with(Features::SHA);
        }
        if ecx & GFNI != 0 {
            all = all.with(Features::GFNI);
        }
        if edx & 1 << 4 != 0 {
            all = all.with(Features::DOT);
        }
        if eax & 1 != 0 {
            all = all.with(Features::SHA512);
        }
        if eax & 1 << 4 != 0 {
            all = all.with(Features::VNNI);
        }
        if ebx & EBX == EBX && ecx & ECX == ECX && registers & REGISTERS == REGISTERS {
            all = all.with(Features::AVX512);
        }
        all
    }

    /// Whether every feature of `other` is there.
    #[must_use]
    pub const fn has(self, other: Features) -> bool {
        self.0 & other.0 == other.0
    }

    /// Both sets of features.
    #[must_use]
    pub const fn with(self, other: Features) -> Features {
        Features(self.0 | other.0)
    }
}

/// Where each ARM register lives. One plan holds for a whole machine, and every unit is entered and
/// left in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// Part of every key and file: two plans that differ have different numbers.
    pub id: u32,
    pub map: RegisterMap,
    /// The general registers of `map` that are in a host register, and which that is.
    pub general: [(u8, u8); 8],
    pub features: Features,
    /// Whether the machine is wide: its kernel has 48 bits of address in each half, and [`host::ADDED`] is added to
    /// each address (docs/interfaces/wide-machines.md, section 8).
    pub wide: bool,
    /// The vCPUs' time-stamp counters may stand apart (docs/interfaces.md, [`Boot.clocks_apart`](../../../docs/interfaces.md#clocks-apart)). So each
    /// reading of the ARM counter is raised to the last one that any vCPU was given: a kernel's by its own code, at [`GIVEN`], and a program's by the host.
    pub apart: bool,
}

/// From the vCPU's registers: where ring 0's window has the last reading of the counter that any vCPU was given.
pub const GIVEN: usize = 0x18000;

/// The ARM registers that are in a host register wherever units meet: those that most often pass something
/// from one to another, by what programs do. 31 is SP. Units have [`host::OWN`] for the others.
///
/// What they are depends on the compiler: LLVM takes X8 and X9 first for what lives between two calls. So
/// these are for Linux's programs, most of which GCC makes, and [`MACOS`] is for those that Apple's makes.
const LINUX: [u8; 8] = [0, 1, 2, 19, 20, 21, 30, 31];
const MACOS: [u8; 8] = [0, 1, 8, 9, 19, 20, 30, 31];
/// The host registers for them: the ones with shorter encodings first.
const HOST: [u8; 8] = [7, 6, 3, 12, 13, 14, 15, 11];
/// The vector registers in the order they get a host register: those that calls don't keep first.
const V: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 8, 9,
    10, 11, 12, 13, 14, 15,
];
/// The vector registers that translated code has for itself inside one ARM instruction. An instruction
/// for SHA-256 reads `xmm0`, and many know the first 16 only.
const V_SCRATCH: [u8; 3] = [0, 14, 15];

impl Plan {
    /// The plan for a host with these features.
    #[must_use]
    pub fn new(features: Features) -> Plan {
        Plan::of(LINUX, 5, features)
    }

    /// The same for a machine that runs macOS.
    #[must_use]
    pub fn for_macos(features: Features) -> Plan {
        Plan::of(MACOS, 7, features)
    }

    /// The same for a wide machine.
    #[must_use]
    pub fn for_wide(features: Features) -> Plan {
        Plan {
            wide: true,
            ..Plan::of(LINUX, 9, features)
        }
    }

    /// `id` is that of the plan without AVX-512, and the next one is with it.
    fn of(x: [u8; 8], id: u32, features: Features) -> Plan {
        let (id, vectors) = if features.has(Features::AVX512) {
            (id + 1, 32)
        } else {
            (id, 16)
        };
        let mut map = RegisterMap {
            x: [Home::Slot; 32],
            v: [Home::Slot; 32],
        };
        let general = core::array::from_fn(|n| (x[n], HOST[n]));
        for (arm, host) in general {
            map.x[usize::from(arm)] = Home::Reg(host);
        }
        let hosts = (0..vectors).filter(|host| !V_SCRATCH.contains(host));
        for (arm, host) in V.into_iter().zip(hosts) {
            map.v[usize::from(arm)] = Home::Reg(host);
        }
        Plan {
            id,
            map,
            general,
            features,
            wide: false,
            apart: false,
        }
    }

    /// The same for a host whose time-stamp counters stand apart.
    #[must_use]
    pub fn when_apart(self) -> Plan {
        Plan {
            id: self.id + 20,
            apart: true,
            ..self
        }
    }

    /// The vector registers this plan leaves to the inside of one ARM instruction.
    #[must_use]
    pub const fn vector_scratch(&self) -> [u8; 3] {
        V_SCRATCH
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plans() -> [Plan; 12] {
        let [few, all] = [Features::default(), Features::AVX512];
        let plans = [
            Plan::new(few),
            Plan::new(all),
            Plan::for_macos(few),
            Plan::for_macos(all),
            Plan::for_wide(few),
            Plan::for_wide(all),
        ];
        let apart = plans.clone().map(Plan::when_apart);
        core::array::from_fn(|n| if n < 6 { &plans[n] } else { &apart[n - 6] }.clone())
    }

    #[test]
    fn sp_is_in_the_same_register_in_every_plan() {
        // The monitor's own ways between the levels count on it.
        assert!(plans().iter().all(|plan| plan.map.x[31] == Home::Reg(11)));
    }

    fn registers(homes: &[Home; 32]) -> impl Iterator<Item = u8> {
        homes.iter().filter_map(|home| match home {
            Home::Reg(register) => Some(*register),
            _ => None,
        })
    }

    fn set(numbers: impl Iterator<Item = u8>) -> u32 {
        numbers.fold(0, |set, number| {
            assert_eq!(set & 1 << number, 0, "register {number} twice");
            set | 1 << number
        })
    }

    #[test]
    fn every_general_register_has_exactly_one_task() {
        for plan in plans() {
            let fixed = [host::RETURNS, host::STATE]
                .into_iter()
                .chain(host::SCRATCH)
                .chain(host::OWN);
            assert_eq!(set(registers(&plan.map.x).chain(fixed)), 0xffff);
        }
    }

    #[test]
    fn every_vector_register_has_exactly_one_task() {
        for (plan, all) in plans().into_iter().zip([0xffff, u32::MAX].repeat(6)) {
            assert_eq!(
                set(registers(&plan.map.v).chain(plan.vector_scratch())),
                all
            );
        }
    }

    #[test]
    fn avx512_takes_the_whole_set_and_the_registers() {
        let all = Features::of([u32::MAX; 2], [0; 2], 0xe7);
        assert_eq!(
            all,
            Features::AVX512.with(Features::SHA).with(Features::GFNI)
        );
        let few = Features::SHA.with(Features::GFNI);
        // The system keeps the registers to itself; and a CPU before Ice Lake.
        assert_eq!(Features::of([u32::MAX; 2], [0; 2], 0x7), few);
        assert_eq!(Features::of([u32::MAX, 1 << 8], [0; 2], 0xe7), few);
        assert_eq!(Features::of([0; 2], [0; 2], 0xe7), Features::default());
        assert_eq!(Features::of([0; 2], [1, 0], 7), Features::SHA512);
        assert_eq!(Features::of([0; 2], [1 << 4, 0], 7), Features::VNNI);
        assert_eq!(Features::of([0; 2], [0, 1 << 4], 7), Features::DOT);
    }

    #[test]
    fn plans_that_differ_have_different_numbers() {
        let plans = plans();
        for (at, plan) in plans.iter().enumerate() {
            for other in &plans[at + 1..] {
                let says = |plan: &Plan| (plan.map.clone(), plan.wide, plan.apart);
                assert_ne!(says(plan), says(other));
                assert_ne!(plan.id, other.id);
            }
        }
    }
}
