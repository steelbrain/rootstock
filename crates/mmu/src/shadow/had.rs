//! Where in the low half an address space has had global pages since its tables were empty.
//!
//! A `TLBI` for a page that is global concerns each space that may have it, and few do: macOS's programs share gigabytes of libraries, and each
//! has a few hundred of their pages. To find that out by the tables is a walk through up to four, which are in no near cache any more, for
//! each `TLBI` that a space has missed while others ran. These bits lie in four lines for a space, and say "never" for some nine of ten.
//!
//! What they say beyond that may be wrong: a page that has gone is still said to be there, and one may be taken for another.
//!
//! Asked only by a space that has missed some, and written as a fault maps a global page.

/// A bit is for so much: what a fault maps at once where pages have 16 KiB, as [`TOGETHER`](crate::walk::TOGETHER) says.
const PIECE_BITS: u32 = 16;
const WORDS: usize = 32;
/// To ask for more pieces than this takes as long as to walk.
const MANY: u64 = 16;

/// Of one set.
#[derive(Debug)]
pub(super) struct Had([u64; WORDS]);

/// The word and the bit of a piece.
fn place(piece: u64) -> (usize, u64) {
    let bit = piece.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - (64 * WORDS).ilog2());
    ((bit / 64) as usize, 1 << (bit % 64))
}

impl Had {
    pub(super) const NONE: Had = Had([0; WORDS]);

    /// Pages come, somewhere in the `1 << bits` bytes that `va` is in.
    #[inline]
    pub(super) fn add(&mut self, va: u64, bits: u32) {
        if bits > PIECE_BITS {
            self.add_many(va, bits);
            return;
        }
        let (word, bit) = place(va >> PIECE_BITS);
        self.0[word] |= bit;
    }

    #[cold]
    #[inline(never)]
    fn add_many(&mut self, va: u64, bits: u32) {
        let all = &mut self.0;
        let count = 1_u64 << (bits - PIECE_BITS);
        if count > (WORDS * 8) as u64 {
            all.fill(!0);
            return;
        }
        let first = va >> PIECE_BITS & !(count - 1);
        for piece in first..first + count {
            let (word, bit) = place(piece);
            all[word] |= bit;
        }
    }

    /// Whether the set may have a page between two addresses.
    #[inline]
    pub(super) fn may_have(&self, (first, last): (u64, u64)) -> bool {
        let (first, last) = (first >> PIECE_BITS, last >> PIECE_BITS);
        last - first >= MANY
            || (first..=last).any(|piece| {
                let (word, bit) = place(piece);
                self.0[word] & bit != 0
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_set_has_had_is_found_by_each_of_its_addresses() {
        let mut had = Had::NONE;
        had.add(0x1_8000_c000, 14);
        had.add(0x2_0000_0000, 21);
        for at in [0x1_8000_0000, 0x1_8000_ffff, 0x2_0000_0000, 0x2_001f_ffff] {
            assert!(had.may_have((at, at)), "{at:#x}");
        }
        assert!(had.may_have((0x1_7fff_ffff, 0x1_8000_0000)));
        assert!(!Had::NONE.may_have((0x1_8000_c000, 0x1_8000_ffff)));
    }

    #[test]
    fn a_set_with_very_large_pages_may_have_any() {
        let mut had = Had::NONE;
        had.add(0x40_0000_0000, 30);
        assert!(had.may_have((0x40_2345_0000, 0x40_2345_0fff)));
    }

    /// As many pages as macOS's programs have, by four in 2 MiB and anywhere in 4 GiB, and few of the others are taken for one.
    #[test]
    fn of_pages_that_a_set_never_had_few_are_taken_for_one() {
        let mut had = Had::NONE;
        let mut seed = 1_u64;
        let mut below = |most: u64| {
            seed = seed.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (seed >> 32) % most
        };
        for _ in 0..60 {
            let first = below(2048) << 21;
            (0..4).for_each(|_| had.add(first + (below(128) << 14), 14));
        }
        let wrong = (0..4000).filter(|_| {
            let at = below(1 << 18) << 14;
            had.may_have((at, at + 0x3fff))
        });
        let wrong = wrong.count();
        assert!((1..800).contains(&wrong), "{wrong} of 4000");
    }
}
