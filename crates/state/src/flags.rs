//! NZCV, in ARM's form, in the saved form and in EFLAGS.
//!
//! The saved form is `ax` as `lahf` and `seto al` leave it after a subtraction. So three instructions
//! save the flags, and `add al, 0x7f` with `sahf` puts them back into EFLAGS without `popf`.
//! Nobody outside this module takes it apart.

use unit::FlagsAt;

/// NZCV as `MRS x, NZCV` gives it: bits 31 to 28.
pub type Nzcv = u32;

const N: Nzcv = 1 << 31;
const Z: Nzcv = 1 << 30;
const C: Nzcv = 1 << 29;
const V: Nzcv = 1 << 28;

/// The saved form. Only four of its bits mean anything; the others are whatever `lahf` left.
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

    /// NZCV = 0000.
    pub const CLEAR: Flags = Flags::from_arm(0);

    /// The saved form of ARM's flags.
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
        Flags(saved)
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
    }
}

/// The flags among EFLAGS that instructions of arithmetic set.
pub const ARITHMETIC: u64 = 1 << 0 | 1 << 2 | 1 << 4 | 1 << 6 | 1 << 7 | 1 << 11;

/// [`to_arm`]'s inverse: those of [`ARITHMETIC`] that stand for `nzcv`, which the form `at` must be able
/// to hold. Nothing is set where the flags are not in EFLAGS.
#[must_use]
pub const fn to_eflags(at: FlagsAt, nzcv: Nzcv) -> u64 {
    let (n, z) = (nzcv & N != 0, nzcv & Z != 0);
    let (c, v) = (nzcv & C != 0, nzcv & V != 0);
    let (carry, unordered, zero, sign, overflow) = match at {
        FlagsAt::Saved | FlagsAt::SavedAnd(_) => return 0,
        FlagsAt::Borrow => (!c, false, z, n, v),
        FlagsAt::Carry => (c, false, z, n, v),
        FlagsAt::Logic => (false, false, z, n, false),
        FlagsAt::FpCompare { .. } if v => (true, true, true, false, false),
        FlagsAt::FpCompare { .. } if z => (false, false, true, false, false),
        FlagsAt::FpCompare { swapped } => (n != swapped, false, false, false, false),
    };
    carry as u64
        | (unordered as u64) << 2
        | (zero as u64) << 6
        | (sign as u64) << 7
        | (overflow as u64) << 11
}

#[cfg(test)]
mod tests {
    use unit::HostFlags;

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

    /// `lahf` also stores the parity and the auxiliary carry.
    #[test]
    fn the_other_bits_of_the_saved_form_mean_nothing() {
        for flags in 0..16 {
            let arm = flags << 28;
            let saved = Flags(Flags::from_arm(arm).0 | 1 << 12 | 1 << 10);
            assert_eq!(to_arm(FlagsAt::Saved, saved, 0), arm);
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
