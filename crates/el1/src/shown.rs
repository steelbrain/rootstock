//! The identification registers as one list, for a machine that is saved. A guest reads them once and goes by them for good, so the machine that
//! goes on shows it the values that it knows, and not its own.
//!
//! **Whether it may** is decided field by field: [`Identity::covers`]. Arm orders most fields, so that a higher value has all that a lower one
//! has. There this CPU may have more than was said, which nobody who goes by the old value can notice. A field of
//! another kind has to be the same. So a new feature here ends no saved session. Not telling of a feature any more ends none either, as long as its
//! instructions are there: what counts is what this CPU can do, and not what it tells a guest that starts anew. Taking the instructions away ends those
//! that were told.
use a64::SysReg;

use crate::{Absent, Identity, identity::PA_RANGE_WIDE};

/// The registers outside of the range that Arm keeps for identification, and those in it: S3_0_C0_C1_0 to S3_0_C0_C7_7.
const APART: [SysReg; 5] = [
    SysReg::MIDR_EL1,
    SysReg::REVIDR_EL1,
    SysReg::AIDR_EL1,
    SysReg::CTR_EL0,
    SysReg::CLIDR_EL1,
];
const RANGE: usize = 7 * 8;
pub const SHOWN: usize = APART.len() + RANGE;

/// What a guest reads, or read, in each.
pub type Shown = [u64; SHOWN];

/// What this CPU can't do as the guest was told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lacks {
    pub register: SysReg,
    /// The lowest bit of the field.
    pub at: u32,
    /// The field there and here.
    pub was: u8,
    pub is: u8,
}

/// The number at `at` of the list.
fn register(at: usize) -> SysReg {
    APART.get(at).copied().unwrap_or_else(|| {
        let at = (at - APART.len()) as u16;
        SysReg::new(3, 0, 0, at / 8 + 1, at % 8)
    })
}

/// Where it is in the list.
fn place(register: SysReg) -> Option<usize> {
    if let Some(at) = APART.iter().position(|&other| other == register) {
        return Some(at);
    }
    let is_there =
        (register.op0(), register.op1(), register.crn()) == (3, 0, 0) && register.crm() != 0;
    is_there.then(|| APART.len() + usize::from((register.crm() - 1) * 8 + register.op2()))
}

/// How the fields of a register go, 4 bits each, the highest first:
/// - `u`: a higher value has all that a lower one has. `s`: so too, but the values are signed, and 0xf is none;
/// - `n`: 0 is none, and other values are apart;
/// - `b`: each bit is an ease of its own, and a guest that wasn't told does more than it has to;
/// - `p`: the width of physical addresses, which is the machine's own, or what a wide one says;
/// - `.`: a name and no promise;
/// - `=`: anything else. A count that says which of several are the special ones, a form of another register, a part of a version whose
///   other part is elsewhere, or not looked at yet.
fn fields(register: SysReg) -> &'static [u8; 16] {
    match register {
        SysReg::MIDR_EL1 | SysReg::REVIDR_EL1 | SysReg::AIDR_EL1 => b"................",
        // DIC and IDC. IminLine: whoever goes by shorter lines is right too.
        SysReg::CTR_EL0 => b"========b======u",
        SysReg::ID_AA64PFR0_EL1 => b"uuuuuuuuuussuuuu",
        SysReg::ID_AA64PFR1_EL1 => b"uuuuu=u=uu===uuu",
        SysReg::ID_AA64ISAR0_EL1 => b"uuuuuuuuuuuuuuu=",
        SysReg::ID_AA64ISAR1_EL1 => b"uuuuuuuunnuuunnu",
        SysReg::ID_AA64ISAR2_EL1 => b"uuuu=uuuu=uunnuu",
        SysReg::ID_AA64MMFR0_EL1 => b"uu==u===ssuuuuup",
        SysReg::ID_AA64MMFR1_EL1 => b"uuuuuuuuu=uuuuuu",
        // IDST changes which exception a program's read of these registers is.
        SysReg::ID_AA64MMFR2_EL1 => b"uuuu=u=uuu=uuuuu",
        // The last breakpoints of those that there are could go by a context. With more behind them they are others, but none does so here.
        SysReg::ID_AA64DFR0_EL1 => b"==u=uusu=uuuunn=",
        _ => b"================",
    }
}

/// Whether a CPU whose field `is` this does all that `was` promises.
fn has(rule: u8, was: u8, is: u8) -> bool {
    let signed = |value: u8| (value << 4).cast_signed();
    match rule {
        b'u' => was <= is,
        b's' => signed(was) <= signed(is),
        b'n' => was == 0 || was == is,
        b'b' => was & !is == 0,
        b'p' => was == is || u64::from(was) == PA_RANGE_WIDE,
        b'.' => true,
        _ => was == is,
    }
}

impl Identity {
    /// What a guest reads here.
    #[must_use]
    pub fn shown(&self) -> Shown {
        core::array::from_fn(|at| self.read(register(at), 0).unwrap_or(0))
    }

    /// Whether this CPU by itself can go on as one that has shown these. What it only doesn't tell of it can do.
    ///
    /// # Errors
    /// The first field that it can't have.
    pub fn covers(&self, before: &Shown) -> Result<(), Lacks> {
        let own = Identity {
            before: None,
            wide: false,
            absent: Absent {
                halves: false,
                ..self.absent
            },
            ..*self
        };
        for (at, (&was, is)) in before.iter().zip(own.shown()).enumerate() {
            let register = register(at);
            for (&rule, at) in fields(register).iter().rev().zip((0..64).step_by(4)) {
                let [was, is] = [was, is].map(|value| (value >> at & 15) as u8);
                if !has(rule, was, is) {
                    return Err(Lacks {
                        register,
                        at,
                        was,
                        is,
                    });
                }
            }
        }
        Ok(())
    }

    /// What the guest knows of a register from before. But one whose machine becomes a wide one is told that from then on ([`Identity::wide`]),
    /// and hears nothing less if it is saved then and begins as another once more.
    pub(crate) fn known(&self, register: SysReg) -> Option<u64> {
        const PA_RANGE: u64 = 0xf;
        let before = self.before?[place(register)?];
        Some(match register {
            SysReg::ID_AA64MMFR0_EL1 => {
                before & !PA_RANGE | (before & PA_RANGE).max(self.pa_range())
            }
            _ => before,
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::sync::LazyLock;

    use a64::Need;

    use super::*;
    use crate::identity::MIDR;

    const HERE: Identity = Identity {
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
        numbering: gic::Numbering::By16,
        before: None,
    };

    fn lacks(was: &Shown) -> Option<(SysReg, u32)> {
        HERE.covers(was)
            .err()
            .map(|lacks| (lacks.register, lacks.at))
    }

    fn with(register: SysReg, at: u32, field: u64) -> Shown {
        let mut shown = HERE.shown();
        let word = &mut shown[place(register).unwrap()];
        *word = *word & !(0xf << at) | field << at;
        shown
    }

    #[test]
    fn each_register_has_its_place() {
        for at in 0..SHOWN {
            assert_eq!(place(register(at)), Some(at));
        }
        assert_eq!(place(SysReg::MPIDR_EL1), None);
        assert_eq!(place(SysReg::CNTFRQ_EL0), None);
    }

    #[test]
    fn who_was_told_less_goes_on_and_who_was_told_more_does_not() {
        use SysReg as R;
        assert_eq!(lacks(&HERE.shown()), None);
        for (register, at, less, more) in [
            (R::ID_AA64ISAR0_EL1, 20, Some(0), 3),
            (R::ID_AA64ISAR0_EL1, 60, None, 1),
            (R::ID_AA64PFR0_EL1, 32, None, 1),
            // Signed: 0xf is no floating point, 1 has half precision.
            (R::ID_AA64PFR0_EL1, 16, Some(0xf), 2),
            (R::ID_AA64PFR0_EL1, 20, Some(0), 2),
            // 64 KiB pages: there are none here, which 0xf says.
            (R::ID_AA64MMFR0_EL1, 24, None, 0),
            (R::ID_AA64MMFR0_EL1, 28, Some(0xf), 1),
            (R::ID_AA64MMFR1_EL1, 20, Some(1), 3),
            // Signed pointers of another kind are neither more nor less.
            (R::ID_AA64ISAR1_EL1, 8, Some(0), 2),
            (R::ID_AA64DFR0_EL1, 12, Some(1), 6),
            (R::ID_AA64DFR0_EL1, 20, Some(1), 4),
            (R::ID_AA64DFR0_EL1, 28, None, 1),
            (R::ID_AA64MMFR2_EL1, 36, None, 0),
            (R::CTR_EL0, 0, Some(3), 5),
            (R::CTR_EL0, 28, Some(8), 0xb),
            (R::CTR_EL0, 28, Some(8), 0xa),
            (R::CLIDR_EL1, 0, None, 1),
            (R::ID_PFR0_EL1, 0, None, 1),
        ] {
            if let Some(less) = less {
                assert_eq!(lacks(&with(register, at, less)), None, "{register} {at}");
            }
            let refused = lacks(&with(register, at, more));
            assert_eq!(refused, Some((register, at)), "{more}");
        }
        // Another name is no other CPU.
        assert_eq!(lacks(&with(SysReg::MIDR_EL1, 4, 9)), None);
    }

    #[test]
    fn a_machine_that_goes_on_reads_as_it_did_and_the_rest_is_its_own() {
        static BEFORE: Shown = {
            let mut shown = [0; SHOWN];
            shown[0] = 0x610f_0000;
            shown[SHOWN - 1] = 7;
            shown[APART.len() + 6 * 8] = 2;
            shown
        };
        let on = Identity {
            before: Some(&BEFORE),
            ..HERE
        };
        assert_eq!(on.read(SysReg::MIDR_EL1, 0), Some(0x610f_0000));
        assert_eq!(on.read(SysReg::ID_AA64ISAR0_EL1, 0), Some(0));
        assert_eq!(on.shown(), BEFORE);
        for own in [SysReg::MPIDR_EL1, SysReg::CNTFRQ_EL0] {
            assert_eq!(on.read(own, 2), HERE.read(own, 2));
        }
        // It is measured by what it can do, not by what it shows.
        assert_eq!(on.covers(&HERE.shown()), Ok(()));
    }

    /// Its programs have chosen their code in half precision when they began.
    #[test]
    fn a_guest_that_was_told_of_half_precision_goes_on_where_nobody_is_told() {
        static TOLD: LazyLock<Shown> = LazyLock::new(|| HERE.shown());
        let on = Identity {
            absent: Absent::of_slow_halves(false),
            before: Some(&*TOLD),
            ..HERE
        };
        assert_eq!(on.covers(&TOLD), Ok(()));
        assert_eq!(on.shown(), *TOLD);
        assert!(on.offers(Need::Fp16) && on.offers(Need::Fhm));
        // And the other way: a monitor from before goes on with a guest that wasn't told.
        let untold = Identity { before: None, ..on }.shown();
        assert_ne!(untold, *TOLD);
        assert_eq!(lacks(&untold), None);
    }

    #[test]
    fn a_machine_that_becomes_a_wide_one_says_48_bits_of_physical_address_from_then_on() {
        static NARROW: LazyLock<Shown> = LazyLock::new(|| HERE.shown());
        static WIDE: LazyLock<Shown> = LazyLock::new(|| Identity { wide: true, ..HERE }.shown());
        let told = HERE.read(SysReg::ID_AA64MMFR0_EL1, 0).unwrap();
        assert_eq!(told & 0xf, 2);
        for (before, wide) in [(&NARROW, true), (&WIDE, true), (&WIDE, false)] {
            let on = Identity {
                wide,
                before: Some(&**before),
                ..HERE
            };
            assert_eq!(on.covers(before), Ok(()));
            assert_eq!(on.shown(), *WIDE);
            assert_eq!(on.read(SysReg::ID_AA64MMFR0_EL1, 0), Some(told & !0xf | 5));
        }
        // No machine of this width has said anything else.
        for other in [0, 1, 3, 4] {
            let lacks = lacks(&with(SysReg::ID_AA64MMFR0_EL1, 0, other));
            assert_eq!(lacks, Some((SysReg::ID_AA64MMFR0_EL1, 0)));
        }
    }
}
