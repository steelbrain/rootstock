//! NZCV, in ARM's form, in the saved form and in EFLAGS.
//!
//! The saved form is `ax` as `lahf` and `seto al` leave it after a subtraction. So three instructions
//! save the flags, and `add al, 0x7f` with `sahf` puts them back into EFLAGS without `popf`.
//! Nobody outside this module takes it apart.

use unit::{Compared, FlagsAt, How, RegisterMap};

/// NZCV as `MRS x, NZCV` gives it: bits 31 to 28. On Apple's CPUs a program can have two more behind them: [`INTEL`].
pub type Nzcv = u32;

/// PF and AF, Intel's flags for an even number of ones in the lowest byte of a result and for a carry out of its lowest four bits,
/// where a program finds them in NZCV that has [`unit::Ctx::INTEL_FLAGS`].
pub const INTEL: Nzcv = PARITY | HALF_CARRY;
const PARITY: Nzcv = 1 << 26;
const HALF_CARRY: Nzcv = 1 << 27;

const N: Nzcv = 1 << 31;
const Z: Nzcv = 1 << 30;
const C: Nzcv = 1 << 29;
const V: Nzcv = 1 << 28;

/// The saved form. Four of its bits mean something, and in a program with [`unit::Ctx::INTEL_FLAGS`] two more, which are where `lahf`
/// has them. The others are whatever that left.
#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
pub struct Flags(pub u32);

impl Flags {
    const SIGN: u32 = 1 << 15;
    const ZERO: u32 = 1 << 14;
    /// Always 1 in what `lahf` stores.
    const ONE: u32 = 1 << 9;
    /// x86's carry after a subtraction: the inverse of C.
    const BORROW: u32 = 1 << 8;
    const OVERFLOW: u32 = 1 << 0;
    const PARITY: u32 = 1 << 10;
    const HALF_CARRY: u32 = 1 << 12;

    /// NZCV = 0000.
    pub const CLEAR: Flags = Flags::from_arm(0);

    /// The saved form of ARM's flags, and of those of [`INTEL`].
    #[must_use]
    pub const fn from_arm(nzcv: Nzcv) -> Flags {
        let mut saved = Flags::ONE;
        if nzcv & N != 0 {
            saved |= Flags::SIGN;
        }
        if nzcv & Z != 0 {
            saved |= Flags::ZERO;
        }
        if nzcv & C == 0 {
            saved |= Flags::BORROW;
        }
        if nzcv & V != 0 {
            saved |= Flags::OVERFLOW;
        }
        if nzcv & PARITY != 0 {
            saved |= Flags::PARITY;
        }
        if nzcv & HALF_CARRY != 0 {
            saved |= Flags::HALF_CARRY;
        }
        Flags(saved)
    }

    /// The saved form of the flags at a point of a unit, as [`to_arm`] has them, and PF and AF with them. Those mean something only in a
    /// program that has [`unit::Ctx::INTEL_FLAGS`].
    #[must_use]
    pub const fn at(at: FlagsAt, saved: Flags, eflags: u64) -> Flags {
        let intel = match at {
            FlagsAt::Borrow | FlagsAt::Carry | FlagsAt::Logic => {
                (if eflags & 1 << 2 != 0 { PARITY } else { 0 })
                    | (if eflags & 1 << 4 != 0 { HALF_CARRY } else { 0 })
            }
            // A comparison of floating-point numbers clears both.
            FlagsAt::FpCompare { .. } => 0,
            _ => return saved,
        };
        Flags::from_arm(to_arm(at, saved, eflags) | intel)
    }

    /// Those of [`INTEL`].
    #[must_use]
    pub const fn intel(self) -> Nzcv {
        (if self.0 & Flags::PARITY != 0 {
            PARITY
        } else {
            0
        }) | (if self.0 & Flags::HALF_CARRY != 0 {
            HALF_CARRY
        } else {
            0
        })
    }

    const fn to_arm(self) -> Nzcv {
        nzcv(
            self.0 & Flags::SIGN != 0,
            self.0 & Flags::ZERO != 0,
            self.0 & Flags::BORROW == 0,
            self.0 & Flags::OVERFLOW != 0,
        )
    }
}

const fn nzcv(n: bool, z: bool, c: bool, v: bool) -> Nzcv {
    (if n { N } else { 0 })
        | (if z { Z } else { 0 })
        | (if c { C } else { 0 })
        | (if v { V } else { 0 })
}

/// ARM's flags at a point of a unit, from where its side table says they are.
#[must_use]
pub const fn to_arm(at: FlagsAt, saved: Flags, eflags: u64) -> Nzcv {
    let carry = eflags & 1 << 0 != 0;
    let unordered = eflags & 1 << 2 != 0;
    let zero = eflags & 1 << 6 != 0;
    let sign = eflags & 1 << 7 != 0;
    let overflow = eflags & 1 << 11 != 0;
    match at {
        FlagsAt::Saved | FlagsAt::SavedAnd(_) => saved.to_arm(),
        FlagsAt::Borrow => nzcv(sign, zero, !carry, overflow),
        FlagsAt::Carry => nzcv(sign, zero, carry, overflow),
        FlagsAt::Logic => nzcv(sign, zero, false, false),
        // ucomisd sets ZF, PF and CF for unordered operands, CF alone for "below", ZF alone for
        // "equal" and nothing for "above".
        FlagsAt::FpCompare { .. } if unordered => nzcv(false, false, true, true),
        FlagsAt::FpCompare { .. } if zero => nzcv(false, true, true, false),
        FlagsAt::FpCompare { swapped } => {
            let less = carry != swapped;
            nzcv(less, false, !less, false)
        }
        // By the operands, which are not here: `of_operands`.
        FlagsAt::Of { .. } | FlagsAt::Chain { .. } | FlagsAt::Word => saved.to_arm(),
    }
}

/// What a comparison of these two sets the flags to. `wide`: all 64 bits of them count, and not the lower half.
#[must_use]
pub const fn of_operands(how: How, wide: bool, a: u64, b: u64) -> Nzcv {
    // The lower half where the sign and the carry of 64 bits are its own.
    let up = if wide { 0 } else { 32 };
    let (a, b) = (a << up, b << up);
    let (result, c, v) = match how {
        How::Sub => (
            a.wrapping_sub(b),
            a >= b,
            a.cast_signed().overflowing_sub(b.cast_signed()).1,
        ),
        How::Add => (
            a.wrapping_add(b),
            a.overflowing_add(b).1,
            a.cast_signed().overflowing_add(b.cast_signed()).1,
        ),
        How::And => (a & b, false, false),
    };
    nzcv(result >> 63 != 0, result == 0, c, v)
}

/// Whether a condition holds, by its number in ARM's instructions.
#[must_use]
pub const fn holds(cond: u8, flags: Nzcv) -> bool {
    let (n, z) = (flags & N != 0, flags & Z != 0);
    let (c, v) = (flags & C != 0, flags & V != 0);
    let first = match cond >> 1 {
        0 => z,
        1 => c,
        2 => n,
        3 => v,
        4 => c && !z,
        5 => n == v,
        6 => n == v && !z,
        _ => return true,
    };
    first != (cond & 1 != 0)
}

/// The saved form of what rows have by the values of their operands. `None`: `at` says nothing of these.
#[must_use]
pub fn of_values(at: FlagsAt, operands: &[u64; RegisterMap::OPERANDS]) -> Option<Flags> {
    let mut pairs = operands.as_chunks().0.iter();
    let mut next = |Compared { how, wide }: Compared| {
        let [a, b] = pairs.next().copied().unwrap_or_default();
        of_operands(how, wide, a, b)
    };
    let nzcv = match at {
        FlagsAt::Of { how, wide } => next(Compared { how, wide }),
        FlagsAt::Chain { first, then } => {
            let first = next(first);
            then.into_iter().flatten().fold(first, |flags, link| {
                let compared = next(link.compared);
                if holds(link.cond, flags) {
                    compared
                } else {
                    Nzcv::from(link.nzcv) << 28
                }
            })
        }
        FlagsAt::Word => return Some(Flags(operands[0] as u32)),
        _ => return None,
    };
    Some(Flags::from_arm(nzcv))
}

/// The flags among EFLAGS that instructions of arithmetic set.
pub const ARITHMETIC: u64 = 1 << 0 | 1 << 2 | 1 << 4 | 1 << 6 | 1 << 7 | 1 << 11;

/// [`to_arm`]'s inverse: those of [`ARITHMETIC`] that stand for `nzcv`, which the form `at` must be able
/// to hold. Those of [`INTEL`] come along where an instruction of integers has made them. Nothing is set where the flags are not in EFLAGS.
#[must_use]
pub const fn to_eflags(at: FlagsAt, nzcv: Nzcv) -> u64 {
    let (n, z) = (nzcv & N != 0, nzcv & Z != 0);
    let (c, v) = (nzcv & C != 0, nzcv & V != 0);
    let (parity, half_carry) = (nzcv & PARITY != 0, nzcv & HALF_CARRY != 0);
    let (carry, parity, half_carry, zero, sign, overflow) = match at {
        FlagsAt::Saved
        | FlagsAt::SavedAnd(_)
        | FlagsAt::Of { .. }
        | FlagsAt::Chain { .. }
        | FlagsAt::Word => return 0,
        FlagsAt::Borrow => (!c, parity, half_carry, z, n, v),
        FlagsAt::Carry => (c, parity, half_carry, z, n, v),
        FlagsAt::Logic => (false, parity, half_carry, z, n, false),
        // Unordered.
        FlagsAt::FpCompare { .. } if v => (true, true, false, true, false, false),
        FlagsAt::FpCompare { .. } if z => (false, false, false, true, false, false),
        FlagsAt::FpCompare { swapped } => (n != swapped, false, false, false, false, false),
    };
    carry as u64
        | (parity as u64) << 2
        | (half_carry as u64) << 4
        | (zero as u64) << 6
        | (sign as u64) << 7
        | (overflow as u64) << 11
}

#[cfg(test)]
mod tests {
    use unit::{HostFlags, Then};

    use super::*;

    const CF: u64 = 1 << 0;
    const PF: u64 = 1 << 2;
    const ZF: u64 = 1 << 6;
    const SF: u64 = 1 << 7;
    const OF: u64 = 1 << 11;
    /// What EFLAGS always has set, beside flags no form looks at.
    const REST: u64 = 1 << 1 | 1 << 4 | 1 << 9 | 1 << 18;

    #[test]
    fn the_saved_form_gives_back_what_it_took() {
        for flags in 0..16 {
            let arm = flags << 28;
            let saved = Flags::from_arm(arm);
            assert_eq!(to_arm(FlagsAt::Saved, saved, !0), arm);
            assert_eq!(to_arm(FlagsAt::SavedAnd(HostFlags(3)), saved, !0), arm);
        }
    }

    #[test]
    fn operands_say_what_arm_makes_of_them() {
        const N: Nzcv = super::N;
        const Z: Nzcv = super::Z;
        const C: Nzcv = super::C;
        const V: Nzcv = super::V;
        let min = 1 << 63;
        for (how, wide, a, b, flags) in [
            (How::Sub, true, 5, 5, Z | C),
            (How::Sub, true, 4, 5, N),
            (How::Sub, true, min, 1, C | V),
            (How::Sub, false, 1 << 40 | 7, 7, Z | C),
            (How::Sub, false, 1 << 31, 1, C | V),
            (How::Add, true, u64::MAX, 1, Z | C),
            (How::Add, true, min - 1, 1, N | V),
            (How::Add, false, 0xffff_ffff, 1, Z | C),
            (How::And, true, min | 1, min, N),
            (How::And, false, min, min, Z),
        ] {
            assert_eq!(
                of_operands(how, wide, a, b),
                flags,
                "{how:?} {wide} {a:#x} {b:#x}"
            );
        }
    }

    #[test]
    fn a_comparison_on_a_condition_says_what_arm_makes_of_it() {
        let compared = |how| Compared { how, wide: true };
        let link = |cond, nzcv, how| {
            Some(Then {
                cond,
                nzcv,
                compared: compared(how),
            })
        };
        // cmp a, b; ccmp c, d, #4, ne; ccmn e, f, #1, eq
        let at = FlagsAt::Chain {
            first: compared(How::Sub),
            then: [link(1, 4, How::Sub), link(0, 1, How::Add)],
        };
        let of = |operands: &[u64; 6]| of_values(at, operands).map(Flags::to_arm);
        assert_eq!(
            of(&[1, 1, 0, 9, 0, 0]),
            Some(Z),
            "the second's own, by which the third compares"
        );
        assert_eq!(of(&[1, 2, 3, 3, u64::MAX, 1]), Some(Z | C));
        assert_eq!(of(&[1, 2, 3, 4, 0, 0]), Some(V), "the last one's own");
        let word = Flags::from_arm(N | V);
        let operands = [word.0.into(), 1, 2, 3, 4, 5];
        assert_eq!(
            of_values(FlagsAt::Word, &operands).map(|flags| flags.0),
            Some(word.0)
        );
        assert!(of_values(FlagsAt::Saved, &operands).is_none());
        for flags in 0..16 {
            for cond in 0..14 {
                let other = holds(cond ^ 1, flags << 28);
                assert_ne!(holds(cond, flags << 28), other, "{cond} {flags}");
            }
        }
    }

    /// `lahf` also stores the parity and the auxiliary carry.
    #[test]
    fn nzcv_has_no_part_of_intels_flags() {
        for flags in 0..16 {
            let arm = flags << 28;
            let saved = Flags(Flags::from_arm(arm).0 | 1 << 12 | 1 << 10);
            assert_eq!(to_arm(FlagsAt::Saved, saved, 0), arm);
        }
    }

    #[test]
    fn intels_flags_go_with_the_others_from_one_form_to_another() {
        for flags in 0..64 {
            let nzcv = flags >> 2 << 28 | (flags & 3) << 26;
            let saved = Flags::from_arm(nzcv);
            assert_eq!(saved.intel(), nzcv & INTEL);
            for at in [FlagsAt::Borrow, FlagsAt::Carry] {
                let eflags = to_eflags(at, nzcv);
                assert_eq!(eflags & !ARITHMETIC, 0);
                let back = Flags::at(at, Flags::CLEAR, eflags);
                assert_eq!(back.0, saved.0, "{at:?} {nzcv:#x}");
            }
            assert_eq!(Flags::at(FlagsAt::Saved, saved, !0).0, saved.0);
            // PF says that a number is none there.
            let compared = FlagsAt::FpCompare { swapped: false };
            assert_eq!(Flags::at(compared, saved, !0).intel(), 0);
        }
    }

    #[test]
    fn a_subtraction_borrows_where_arm_has_no_carry() {
        let at = |eflags| to_arm(FlagsAt::Borrow, Flags::CLEAR, eflags | REST);
        assert_eq!(at(0), C); // 2 - 1
        assert_eq!(at(ZF), Z | C); // 1 - 1
        assert_eq!(at(CF | SF), N); // 1 - 2
        assert_eq!(at(OF), C | V); // the smallest integer - 1
    }

    #[test]
    fn an_addition_carries_as_arm_does() {
        let at = |eflags| to_arm(FlagsAt::Carry, Flags::CLEAR, eflags | REST);
        assert_eq!(at(0), 0);
        assert_eq!(at(ZF | CF), Z | C); // -1 + 1
        assert_eq!(at(SF | OF), N | V); // the largest integer + 1
    }

    #[test]
    fn logic_clears_carry_and_overflow_whatever_is_in_eflags() {
        let at = |eflags| to_arm(FlagsAt::Logic, Flags::CLEAR, eflags | REST);
        assert_eq!(at(CF | OF), 0);
        assert_eq!(at(ZF), Z);
        assert_eq!(at(SF), N);
    }

    #[test]
    fn a_comparison_of_floats_is_the_same_either_way_round() {
        let at =
            |swapped, eflags| to_arm(FlagsAt::FpCompare { swapped }, Flags::CLEAR, eflags | REST);
        assert_eq!((at(false, CF), at(true, 0)), (N, N)); // less
        assert_eq!((at(false, ZF), at(true, ZF)), (Z | C, Z | C)); // equal
        assert_eq!((at(false, 0), at(true, CF)), (C, C)); // greater
        let unordered = ZF | PF | CF;
        assert_eq!((at(false, unordered), at(true, unordered)), (C | V, C | V));
    }

    #[test]
    fn every_form_gives_back_the_flags_it_can_hold() {
        const LESS: Nzcv = N;
        const EQUAL: Nzcv = Z | C;
        const GREATER: Nzcv = C;
        const UNORDERED: Nzcv = C | V;
        let check = |at, nzcv| {
            let eflags = to_eflags(at, nzcv);
            assert_eq!(eflags & !ARITHMETIC, 0);
            assert_eq!(to_arm(at, Flags::CLEAR, eflags | REST), nzcv, "{at:?}");
        };
        for nzcv in (0..16).map(|flags| flags << 28) {
            check(FlagsAt::Borrow, nzcv);
            check(FlagsAt::Carry, nzcv);
            if nzcv & (C | V) == 0 {
                check(FlagsAt::Logic, nzcv);
            }
        }
        for nzcv in [LESS, EQUAL, GREATER, UNORDERED] {
            check(FlagsAt::FpCompare { swapped: false }, nzcv);
            check(FlagsAt::FpCompare { swapped: true }, nzcv);
        }
    }
}
