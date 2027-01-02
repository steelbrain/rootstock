//! Where a wide machine, whose kernel has 48 bits of address in each half, has its addresses in x86's one space of 48 bits
//! (docs/interfaces/wide-machines.md, section 8).

/// What is added to an address for the CPU, by accesses with the rights of EL0.
pub const EL0: u64 = u64::MAX << 47;
/// A part is 2^39 bytes: what one entry of x86's top table is for.
pub const PART: u8 = 39;
/// The start of the high half.
pub const HIGH: u64 = u64::MAX << 48;

/// An address's number is its bits from here on, 8 of them: it says which TiB of its half that is.
pub const NUMBER: u8 = 40;
/// The number of all addresses in the monitor's part, `abi::WIDE_SLOT`, of the low half and of the high one. The high one's is the same in both
/// layouts, so units are the same too, and what one machine wrote to its translation file is right in the other.
pub const USERS_NUMBER: u8 = 150;
pub const KERNELS_NUMBER: u8 = 149;

/// Where Linux has what every program of 48 bits needs: its own first pages, two thirds up, and its stack and libraries, at the end.
pub const PROGRAMS: [u64; 2] = [0xaaaa_aaaa_a000, (1 << 48) - 1];

/// The kernel's last part, where Linux has the window through which it writes its page tables before it has a map of all memory. x86 has no address
/// for it, so it stands in for another: see [`Layout::moved`].
const LAST: u64 = u64::MAX << PART;
/// How much at its end stays without an address, so that no access from an address before that leads behind it.
const ITS_END: u64 = 2 << 20;
/// The one that it stands in for: that beside the monitor's in the first layout, which has the monitor's number, so nobody accesses it.
const BESIDE: u64 = HIGH | 299 << PART;

/// Whether the kernel's address is one that a unit moves by [`Layout::moved`], once its instruction has met such a one.
#[must_use]
pub const fn is_moved(va: u64) -> bool {
    va >= LAST && va < ITS_END.wrapping_neg()
}

/// By how much the kernel's half begins higher than a program's. There are two, as a kernel may lie by chance where one of them has the first pages
/// of programs. No place is bad in both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    shift: u64,
}

impl Layout {
    pub const FIRST: Layout = Layout { shift: 2 << PART };
    pub const SECOND: Layout = Layout { shift: 1 << PART };
    /// For tests alone, whose halves have 47 bits: the kernel's part 257 lies where the program's part 46 does.
    pub const CLASHING: Layout = Layout {
        shift: (45_u64 << PART).wrapping_sub(1 << 47),
    };

    /// What is added to an address for the CPU, by accesses with the rights of EL0 or of EL1.
    #[must_use]
    pub const fn added(self, users: bool) -> u64 {
        if users {
            EL0
        } else {
            self.shift.wrapping_add(1 << 47)
        }
    }

    /// What is added to an address of the kernel's last part before what [`Layout::added`] says, or 0 where no part is free for that.
    #[must_use]
    pub const fn moved(self) -> u64 {
        if self.shift == Layout::FIRST.shift {
            BESIDE.wrapping_sub(LAST)
        } else {
            0
        }
    }

    /// Where the CPU has an ARM address, if it has it at all. The low half is where EL0's accesses find it, and the kernel's last part where
    /// units find it that know of that.
    #[must_use]
    pub const fn to_x86(self, va: u64) -> Option<u64> {
        if va >> 48 == 0 {
            Some(va.wrapping_add(self.added(true)))
        } else if self.moved() != 0 && is_moved(va) {
            Some(
                va.wrapping_add(self.moved())
                    .wrapping_add(self.added(false)),
            )
        } else if self.moved() != 0 && va >> PART == BESIDE >> PART {
            None
        } else {
            let at = va.wrapping_add(self.added(false));
            let bits = at.cast_signed() >> 47;
            if va >= HIGH && (bits == 0 || bits == -1) {
                Some(at)
            } else {
                None
            }
        }
    }

    /// The ARM address that an access with the rights of EL0 or of EL1 meant by one of the CPU's.
    #[must_use]
    pub const fn to_arm(self, at: u64, users: bool) -> u64 {
        let va = at.wrapping_sub(self.added(users));
        if !users && self.moved() != 0 && va >> PART == BESIDE >> PART {
            va.wrapping_sub(self.moved())
        } else {
            va
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_half_has_all_of_x86s_addresses_but_for_the_kernels_last() {
        for (layout, shift) in [(Layout::FIRST, 1 << 40), (Layout::SECOND, 1 << 39)] {
            let to_x86 = |va| layout.to_x86(va);
            assert_eq!(to_x86(0), Some(0xffff_8000_0000_0000));
            assert_eq!(to_x86((1 << 47) - 1), Some(u64::MAX));
            assert_eq!(to_x86(1 << 47), Some(0));
            assert_eq!(to_x86((1 << 48) - 1), Some(0x7fff_ffff_ffff));
            assert_eq!(to_x86(1 << 48), None);
            assert_eq!(to_x86(HIGH - 1), None);
            assert_eq!(to_x86(HIGH), Some(0xffff_8000_0000_0000 + shift));
            assert_eq!(to_x86(u64::MAX - shift), Some(0x7fff_ffff_ffff));
            assert_eq!(to_x86(shift.wrapping_neg()), None);
            assert_eq!(to_x86(u64::MAX), None);
            for va in [0, (1 << 48) - 1, HIGH, u64::MAX - shift] {
                assert_eq!(layout.to_arm(to_x86(va).unwrap(), va < HIGH), va);
            }
        }
    }

    /// It is nobody else's: whoever asks for the monitor's number is not let there.
    #[test]
    fn the_kernels_last_part_is_beside_the_monitors_in_the_first_layout() {
        let layout = Layout::FIRST;
        let beside = 45 << PART;
        assert_eq!((BESIDE >> NUMBER) as u8, KERNELS_NUMBER);
        for users in [false, true] {
            let its = beside_of(layout, users);
            assert_eq!(
                (its >> NUMBER) as u8,
                if users { USERS_NUMBER } else { KERNELS_NUMBER }
            );
        }
        assert_eq!(layout.to_x86(LAST - 1), None);
        assert_eq!(layout.to_x86(LAST), Some(beside));
        let end = ITS_END.wrapping_neg();
        assert_eq!(
            layout.to_x86(end - 1),
            Some(beside + (1 << PART) - ITS_END - 1)
        );
        assert_eq!(layout.to_x86(end), None);
        for va in [LAST, end - 1] {
            assert!(is_moved(va));
            assert_eq!(layout.to_arm(layout.to_x86(va).unwrap(), false), va);
        }
        assert!(!is_moved(LAST - 1) && !is_moved(end));
        assert_eq!(layout.to_x86(BESIDE), None);
        assert_eq!(layout.to_x86(BESIDE - 1), Some(beside - 1));
        assert_eq!(
            layout.to_x86(BESIDE + (1 << PART)),
            Some(beside + (1 << PART))
        );
        // There another of the kernel's parts is at that place.
        assert_eq!(Layout::SECOND.moved(), 0);
        assert_eq!(Layout::SECOND.to_x86(LAST), None);
    }

    /// The address that leads there by the constant alone.
    fn beside_of(layout: Layout, users: bool) -> u64 {
        (45_u64 << PART).wrapping_sub(layout.added(users))
    }

    /// Units have it as a constant, and are the same in both layouts.
    #[test]
    fn an_address_in_the_monitors_part_has_its_number_in_either_layout() {
        // `abi::WIDE_SLOT`.
        const SLOT: u64 = 44;
        let number = |va: u64| (va >> NUMBER) as u8;
        for layout in [Layout::FIRST, Layout::SECOND] {
            for (users, its) in [(true, USERS_NUMBER), (false, KERNELS_NUMBER)] {
                for at in [SLOT << PART, ((SLOT + 1) << PART) - 1] {
                    let va = at.wrapping_sub(layout.added(users));
                    assert_eq!(layout.to_x86(va), Some(at));
                    assert_eq!(number(va), its);
                }
            }
        }
    }
}
