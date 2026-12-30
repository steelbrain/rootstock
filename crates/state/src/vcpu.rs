//! One virtual CPU in memory.

use core::mem::offset_of;

use unit::Ctx;

use crate::Flags;

/// How far into [`Cpu`] the state register points, so that the flags and all of X0 to X30 are one byte of
/// displacement away.
pub const BIAS: usize = 128;

/// How many registers of its own a host keeps for each virtual CPU, in [`Private::regs`].
pub const HOST_REGS: usize = 256;

/// Where [`Private::regs`] is.
const REGS: usize = Vcpu::SAME + offset_of!(Cpu, v) + 8 * 16;

/// All fields of [`Cpu`] are before this, but for `qc`, `rounds` and `work`. The other parts have what units use of them behind it, modulo [`Vcpu::SAME`].
const USED: usize = 904;

/// Where [`Cpu::qc`] is. It meets V0 to V7, which are in registers on every host.
const QC: usize = 1296;

/// Where [`Cpu::rounds`] is, and how many words it has. It meets V16 to V24, which are in registers of a Zen 4.
const ROUNDS: usize = 1552;
const SUMS: usize = 18;

/// Where [`Cpu::work`] is. It meets V27 and V28, which are in registers of a Zen 4, and the debug registers among [`Private::regs`].
const WORK: usize = 1728;

/// Bytes that keep what is behind them away from the fields of [`Cpu`]: see [`Vcpu::SAME`].
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Apart<const N: usize>([u64; N]);

impl<const N: usize> Default for Apart<N> {
    fn default() -> Self {
        Apart([0; N])
    }
}

const _: () = {
    // One that isn't named here doesn't compile, so that nobody adds a field without having seen this.
    let Cpu {
        flags: _,
        x: _,
        sp: _,
        pc: _,
        v: _,
        scratch: _,
        tpidr_el0: _,
        fpcr: _,
        fpsr: _,
        excl_addr: _,
        excl_val: _,
        dit: _,
        seconds: _,
        away: _,
        qc: _,
        between: _,
        rounds: _,
        behind: _,
        work: _,
    } = &Cpu::RESET;
    let end = offset_of!(Cpu, seconds) + size_of::<u32>();
    assert!(end <= USED && offset_of!(Cpu, qc) == QC && offset_of!(Cpu, work) == WORK);
    assert!(QC == Vcpu::SAME + offset_of!(Cpu, v) && size_of::<[[u64; 2]; Cpu::QCS]>() == 8 * 16);
    assert!(WORK == Vcpu::SAME + offset_of!(Cpu, v) + 27 * 16);
    assert!(offset_of!(Cpu, rounds) == ROUNDS);
    assert!(ROUNDS == Vcpu::SAME + offset_of!(Cpu, v) + 16 * 16);
    let shown = [offset_of!(Shown, lookup), offset_of!(Shown, cntvct_mul)];
    assert!(shown[0] == USED && shown[1] < Vcpu::SAME);
    let private = [offset_of!(Private, ctx), offset_of!(Private, switched)];
    assert!(private[0] == USED && private[1] < Vcpu::SAME);
};

/// Three parts at fixed distances, so that the state register reaches all of them in ring 0. The
/// virtual CPUs lie one after the other in guest-physical memory.
#[derive(Clone, Debug)]
#[repr(C)]
pub struct Vcpu {
    pub cpu: Cpu,
    pub shown: Shown,
    pub private: Private,
}

/// The only part ring 3 can write.
#[derive(Clone, Debug)]
#[repr(C, align(4096))]
pub struct Cpu {
    /// Units store them more often than any register.
    pub flags: Flags,
    pub x: [u64; 31],
    /// The stack pointer in use. It is nearly always in a register of the host.
    pub sp: u64,
    /// Valid outside translated code only. It has what follows at a multiple of 16.
    pub pc: u64,
    /// Each register's low half first.
    pub v: [[u64; 2]; 32],
    /// Room for the inside of one ARM instruction.
    pub scratch: [u64; 8],
    pub tpidr_el0: u64,
    pub fpcr: u32,
    /// But for QC, which is in `qc`: [`Cpu::fpsr`] and [`Cpu::set_fpsr`] know both.
    pub fpsr: u32,
    /// The address of the last load-exclusive, and what it read. No instruction is that far up, so
    /// `u64::MAX` is a monitor that is open. [`Cpu::BETWEEN`] says what else may be in it.
    pub excl_addr: u64,
    pub excl_val: [u64; 2],
    /// PSTATE.DIT at EL0, as `MRS` has it: units write it, and at EL1 another place has it.
    pub dit: u64,
    /// How many more jumps to addresses that EL0's first lookup table doesn't have go by the second one alone, until one leaves so that
    /// the first gets the address. It counts down through 0.
    pub seconds: u32,
    pub away: Apart<{ (QC - USED) / 8 }>,
    /// FPSR.QC is set if any bit here is: a saturating instruction adds what differs from the exact
    /// result, with neither a branch nor a flag. Those that follow each other add it to different places, since each waits for
    /// the one before it at the same place.
    pub qc: [[u64; 2]; Cpu::QCS],
    pub between: Apart<{ (ROUNDS - QC) / 8 - 2 * Cpu::QCS }>,
    /// More such room, for all rounds of SHA-512 on a block at once: their next 16 words with the constants added, and where the
    /// constants end.
    pub rounds: [u64; SUMS],
    pub behind: Apart<{ (WORK - ROUNDS) / 8 - SUMS }>,
    /// What units of EL0 and of EL1 have done, if they count it: they do in builds of `xlate` with the feature `work` alone.
    pub work: [Work; 2],
}

/// How much ARM code ran.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Work {
    /// ARM instructions.
    pub words: u64,
    /// The stretches they came in, each of which took [`Work::COSTS`] x86-64 instructions to count.
    pub stretches: u64,
}

impl Work {
    pub const COSTS: u64 = 6;
}

/// Ring 3 can only read it.
#[derive(Clone, Debug, Default)]
#[repr(C, align(4096))]
pub struct Shown {
    pub apart: Apart<{ USED / 8 }>,
    /// The address of EL0's current lookup table, for ring 3; those for ring 0 are in [`Private`].
    pub lookup: u64,
    pub lookup_mask: u64,
    /// The same of the table behind it, `cache::Table::second`.
    pub second: u64,
    pub second_mask: u64,
    pub tpidrro_el0: u64,
    /// The virtual counter is the time stamp counter times `cntvct_mul`, shifted down by 32, plus this.
    pub cntvct_offset: u64,
    pub cntvct_mul: u64,
}

/// Ring 3 has no address for it.
#[derive(Clone, Debug)]
#[repr(C, align(4096))]
pub struct Private {
    pub apart: Apart<{ USED / 8 }>,
    pub ctx: Ctx,
    /// Work for the next entry into the runtime.
    pub pending: u32,
    /// PSTATE.PAN, 0 or 1. EFLAGS.AC follows it.
    pub pan: u64,
    /// The address of ring 0's current lookup table.
    pub lookup: u64,
    pub lookup_mask: u64,
    pub tpidr_el1: u64,
    /// Units do LDTR and STTR of addresses below it: 0, or the end of the low half. The others go by hand.
    pub low_end: u64,
    /// Not 0 while the vCPU has asked for maintenance that a DSB has to finish: such a DSB leaves the unit.
    pub unfinished: u64,
    /// The page of 4 KiB that EL1's last `IC IVAU` was for, by its address, or [`Private::NO_PAGE`] once a DSB
    /// has finished it or the page tables are others. Units pass by the next ones for that page.
    pub recalled: u64,
    /// 1 while units of EL1 may write TTBR0_EL1 and TTBR1_EL1 without telling the host, if PAN is
    /// set as well: then nothing they do reaches the low half before the host is asked. Else 0.
    pub may_switch: u64,
    /// 1 from such a write on, until the host has seen to it: the CPU's tables are those of before.
    pub switched: u64,
    /// For EL0 and EL1: whether code of that level can be entered without the runtime.
    pub ready: [Ready; 2],
    pub behind: Apart<{ (REGS - USED - 112) / 8 }>,
    /// The host's own, numbered as it likes. Those of a host with 48 meet nothing but the places of V8 to V31, see [`Vcpu::SAME`].
    pub regs: [u64; HOST_REGS],
    /// In a wide machine: whose the 512 parts of 512 GiB are, for the tests of a stretch with `LDTR` and `STTR`. The byte of a part of the
    /// low half has [`Private::NOT_USERS`] if units must not do these there or 4 KiB on, and that of a part of the high half
    /// [`Private::NOT_KERNELS`] if that holds for any other access while AC is set.
    pub parts: [u8; 512],
    /// Of which change `parts` tells, as the host counts them.
    pub parts_change: u64,
}

/// What a host needs to go to code of a level by itself: its lookup table is current, and this is its return
/// stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Ready {
    /// What the table's code depends on.
    pub ctx: Ctx,
    /// `rsp`, or 0: only the runtime may enter code of this level.
    pub returns: u64,
}

impl Private {
    /// Is no page's address.
    pub const NO_PAGE: u64 = 1;
    /// Of [`Private::parts`].
    pub const NOT_USERS: u8 = 1;
    pub const NOT_KERNELS: u8 = 2;
}

impl Ready {
    pub const NOT: Ready = Ready {
        ctx: Ctx(0),
        returns: 0,
    };
}

impl Vcpu {
    /// A distance at which two places of a `Vcpu` must not both be in use by units, nor at a multiple of it.
    ///
    /// A Zen 4 gives a load what was last stored there without any wait, and knows the place by the base register and the lower ten bits of
    /// the displacement. So a load at such a distance from a place that was stored just before is given that one's value, until the CPU sees
    /// the mistake and begins again behind it: 20 to 100 cycles, where it hasn't learned that for this very load. And a store there makes it
    /// forget the other. 600 instructions at random over the places of 16 registers took 24 to 110 times as long with such a load behind each
    /// of their stores, and 2.6 to 3.4 times with such a store, against 0.7 and 1.3 times at any other distance.
    pub const SAME: usize = 1024;

    /// All registers zero, no lookup table, and nothing reserved for an exclusive store.
    pub const RESET: Vcpu = Vcpu {
        cpu: Cpu::RESET,
        shown: Shown {
            apart: Apart([0; _]),
            lookup: 0,
            lookup_mask: 0,
            second: 0,
            second_mask: 0,
            tpidrro_el0: 0,
            cntvct_offset: 0,
            cntvct_mul: 0,
        },
        private: Private {
            apart: Apart([0; _]),
            behind: Apart([0; _]),
            ctx: Ctx(0),
            pending: 0,
            pan: 0,
            lookup: 0,
            lookup_mask: 0,
            tpidr_el1: 0,
            low_end: 0,
            unfinished: 0,
            recalled: Private::NO_PAGE,
            may_switch: 0,
            switched: 0,
            ready: [Ready::NOT; 2],
            regs: [0; HOST_REGS],
            parts: [Private::NOT_USERS | Private::NOT_KERNELS; 512],
            parts_change: 0,
        },
    };
}

impl Cpu {
    /// All registers zero, and nothing reserved for an exclusive store.
    pub const RESET: Cpu = Cpu {
        flags: Flags::CLEAR,
        x: [0; 31],
        sp: 0,
        pc: 0,
        v: [[0; 2]; 32],
        scratch: [0; 8],
        tpidr_el0: 0,
        fpcr: 0,
        fpsr: 0,
        excl_addr: u64::MAX,
        excl_val: [0; 2],
        dit: 0,
        seconds: 0,
        away: Apart([0; _]),
        qc: [[0; 2]; Cpu::QCS],
        between: Apart([0; _]),
        rounds: [0; SUMS],
        behind: Apart([0; _]),
        work: [Work {
            words: 0,
            stretches: 0,
        }; 2],
    };

    /// What the byte of [`Cpu::excl_addr`] from bit 48 on becomes once something came between a load-exclusive and its
    /// store-exclusive that others may have a part in: another access, or a way out of the unit. All bits there are the
    /// same in an address that anything can be at, so it is no address then, and nothing is lost.
    pub const BETWEEN: u8 = 0x5a;
    /// The byte's place in [`Cpu::excl_addr`].
    pub const BETWEEN_AT: usize = 6;
    const BETWEEN_BITS: u64 = 0xff << (8 * Cpu::BETWEEN_AT);

    /// Something came between the last load-exclusive and its store.
    pub const fn come_between(&mut self) {
        self.excl_addr =
            self.excl_addr & !Cpu::BETWEEN_BITS | (Cpu::BETWEEN as u64) << (8 * Cpu::BETWEEN_AT);
    }

    /// Whether something [came between](Cpu::BETWEEN).
    #[must_use]
    pub const fn came_between(&self) -> bool {
        self.excl_addr.to_le_bytes()[Cpu::BETWEEN_AT] == Cpu::BETWEEN
    }

    /// Whether the last load-exclusive was at `va`, whatever came between.
    #[must_use]
    pub const fn is_exclusive_at(&self, va: u64) -> bool {
        self.excl_addr == va
            || self.came_between() && (self.excl_addr ^ va) & !Cpu::BETWEEN_BITS == 0
    }

    /// Where the last load-exclusive was, if the monitor is not open. In a wide machine it is a guess for an address with a tag.
    #[must_use]
    pub const fn exclusive_address(&self, wide: bool) -> Option<u64> {
        let address = if self.came_between() {
            // As every bit from 47 on is in an address that x86 has a page for, but for a tag. With 48 bits only those above say it.
            let bit = if wide { 63 } else { 47 };
            let sign = if self.excl_addr >> bit & 1 != 0 {
                Cpu::BETWEEN_BITS
            } else {
                0
            };
            self.excl_addr & !Cpu::BETWEEN_BITS | sign
        } else {
            self.excl_addr
        };
        if address == Cpu::RESET.excl_addr {
            None
        } else {
            Some(address)
        }
    }

    /// How many places say that something saturated.
    pub const QCS: usize = 8;
    /// FPSR.QC: something saturated.
    pub const QC: u32 = 1 << 27;
    /// All that FPSR has.
    pub const FPSR_BITS: u32 = Cpu::QC | 0x9f;
    /// All but those that trap exceptions, which read as 0, as the architecture allows. The lowest three are FEAT_AFP's, and an arm64
    /// host's CPU, which works with the guest's own FPCR, may not have them.
    pub const FPCR_BITS: u32 = if cfg!(target_arch = "aarch64") {
        0x07ff_0000
    } else {
        0x07ff_0007
    };

    /// FPSR, as an ARM program reads it.
    #[must_use]
    pub const fn fpsr(&self) -> u32 {
        let (mut any, mut n) = (0, 0);
        while n < Cpu::QCS {
            any |= self.qc[n][0] | self.qc[n][1];
            n += 1;
        }
        let qc = if any != 0 { Cpu::QC } else { 0 };
        self.fpsr & !Cpu::QC | qc
    }

    /// Writes all of FPSR.
    pub const fn set_fpsr(&mut self, value: u32) {
        self.fpsr = value & Cpu::FPSR_BITS & !Cpu::QC;
        self.qc = [[0; 2]; Cpu::QCS];
        self.qc[0][0] = (value & Cpu::QC) as u64;
    }

    /// Writes FPCR.
    pub const fn set_fpcr(&mut self, value: u32) {
        self.fpcr = value & Cpu::FPCR_BITS;
    }

    /// What translated code depends on in FPCR. Its rounding is no part of that: MXCSR has it.
    #[must_use]
    pub const fn float_ctx(&self) -> Ctx {
        const FIZ: u32 = 1 << 0;
        const AH: u32 = 1 << 1;
        const NEP: u32 = 1 << 2;
        const FZ16: u32 = 1 << 19;
        const FZ: u32 = 1 << 24;
        const DN: u32 = 1 << 25;
        const AHP: u32 = 1 << 26;
        if self.fpcr & (FIZ | AH | NEP) != 0 {
            let is_x86s = self.fpcr & (AH | NEP | DN) == AH | NEP;
            return if is_x86s {
                Ctx::FP_AS_X86
            } else {
                Ctx::FP_BY_HAND
            };
        }
        let mut ctx = Ctx(0);
        if self.fpcr & FZ != 0 {
            ctx = ctx.with(Ctx::FP_FLUSH);
        }
        if self.fpcr & DN != 0 {
            ctx = ctx.with(Ctx::FP_ONE_NAN);
        }
        if self.fpcr & (FZ16 | AHP) != 0 {
            ctx = ctx.with(Ctx::FP_HALF);
        }
        ctx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_and_general_registers_are_one_byte_of_displacement_away() {
        let x = offset_of!(Cpu, x);
        for at in [offset_of!(Cpu, flags), x, x + 30 * 8] {
            assert!(i8::try_from(at as i64 - BIAS as i64).is_ok(), "{at}");
        }
        assert_eq!(offset_of!(Cpu, sp), offset_of!(Cpu, x) + 31 * 8);
    }

    #[test]
    fn vectors_can_be_loaded_aligned() {
        for at in [
            offset_of!(Cpu, v),
            offset_of!(Cpu, qc),
            offset_of!(Cpu, scratch),
            offset_of!(Cpu, rounds),
        ] {
            assert_eq!(at % 16, 0);
        }
    }

    #[test]
    fn what_came_between_a_pair_hides_its_address_and_loses_nothing() {
        for va in [
            0,
            0x1000,
            0x7fff_ffff_fff8,
            0xffff_8000_0000_0000,
            !7,
            0xa500_1234_5678_9ab0,
        ] {
            let mut cpu = Cpu::RESET;
            cpu.excl_addr = va;
            for _ in 0..2 {
                assert!(cpu.is_exclusive_at(va) && !cpu.is_exclusive_at(va ^ 8));
                assert_eq!(cpu.exclusive_address(false), Some(va));
                cpu.come_between();
                assert!(cpu.came_between() && cpu.excl_addr != va);
            }
        }
        let mut open = Cpu::RESET;
        open.come_between();
        assert_eq!(open.exclusive_address(false), None);
        assert!(!open.is_exclusive_at(0));
    }

    #[test]
    fn any_bit_of_qc_is_the_one_in_fpsr() {
        let mut cpu = Cpu::RESET;
        cpu.set_fpsr(1 << 27 | 1 << 4);
        assert_eq!(cpu.fpsr(), 1 << 27 | 1 << 4);
        cpu.set_fpsr(1 << 7);
        assert_eq!(cpu.fpsr(), 1 << 7);
        for (n, half) in (0..Cpu::QCS).flat_map(|n| [(n, 0), (n, 1)]) {
            cpu.qc[n][half] = 1 << 63;
            assert_eq!(cpu.fpsr(), 1 << 27 | 1 << 7);
            cpu.set_fpsr(1 << 7);
            assert_eq!(cpu.fpsr(), 1 << 7);
        }
    }

    #[test]
    fn a_control_register_keeps_the_bits_it_has() {
        let mut cpu = Cpu::RESET;
        cpu.set_fpsr(u32::MAX);
        assert_eq!(cpu.fpsr(), 0x0800_009f);
        cpu.set_fpcr(u32::MAX);
        assert_eq!(cpu.fpcr, Cpu::FPCR_BITS);
        assert_eq!(cpu.fpcr >> 3, 0x07ff_0000 >> 3);
    }

    #[test]
    fn code_depends_on_how_fpcr_takes_denormal_numbers_and_nans_and_not_on_rounding() {
        let mut cpu = Cpu::RESET;
        for (bit, ctx) in [
            (19, Ctx::FP_HALF),
            (22, Ctx(0)),
            (23, Ctx(0)),
            (24, Ctx::FP_FLUSH),
            (25, Ctx::FP_ONE_NAN),
            (26, Ctx::FP_HALF),
        ] {
            cpu.set_fpcr(1 << bit);
            assert_eq!(cpu.float_ctx(), ctx, "bit {bit}");
        }
    }

    #[test]
    fn code_for_numbers_as_x86_has_them_is_the_same_however_denormal_ones_are_taken() {
        const DN: u32 = 1 << 25;
        let mut cpu = Cpu::RESET;
        for bits in 1..8 {
            for others in [0, 1 << 19, 1 << 22, 1 << 24, 1 << 26, DN] {
                cpu.fpcr = bits | others;
                let is_x86s = bits & 6 == 6 && others != DN;
                let expected = if is_x86s {
                    Ctx::FP_AS_X86
                } else {
                    Ctx::FP_BY_HAND
                };
                assert_eq!(cpu.float_ctx(), expected, "{:#x}", cpu.fpcr);
            }
        }
    }

    /// Each part is mapped with rights of its own.
    #[test]
    fn the_parts_share_no_page() {
        assert_eq!(size_of::<Cpu>(), 4096);
        assert_eq!(offset_of!(Vcpu, shown), 4096);
        assert_eq!(offset_of!(Vcpu, private), 8192);
        assert_eq!(size_of::<Vcpu>(), 12288);
    }
}
