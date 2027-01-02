//! What is known of how a page's code runs: [`Notes`]. They are kept with the page across starts, and only the speed of what is made
//! with them depends on them.
use alloc::vec::Vec;

use crate::Words;

/// So many bytes [`Notes::encode`] gives at most.
pub const MOST_BYTES: usize = 512;
/// What the first byte says. Counted up by any change of the form.
const FORM: u8 = 4;
/// What the monitors up to 0.1.0-beta.8 wrote. Behind the ways it had more, which nobody asks for any more.
const BEFORE: u8 = 3;

/// Of a page in one context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notes {
    /// Which ways each of the page's [conditional branches](is_conditional) has taken, by the order of their words.
    ways: Vec<Ways>,
}

/// The ways of a conditional branch that were taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ways {
    /// To the next word.
    pub on: bool,
    pub jumped: bool,
}

/// Whether the instruction is B.cond, BC.cond, CBZ, CBNZ, TBZ or TBNZ.
#[must_use]
pub const fn is_conditional(word: u32) -> bool {
    word >> 24 == 0x54 || matches!(word >> 25 & 0x3f, 0x1a | 0x1b)
}

/// How many words further a conditional branch or a `b` jumps, if it does and the word is one.
#[must_use]
pub const fn jumps_by(word: u32) -> Option<i32> {
    let (bits, from) = match word >> 24 {
        0x14..=0x17 => (26, 0),
        0x36 | 0x37 | 0xb6 | 0xb7 => (14, 5),
        _ if is_conditional(word) => (19, 5),
        _ => return None,
    };
    let above = 32 - bits;
    Some((word >> from << above).cast_signed() >> above)
}

impl Notes {
    /// Of a page of which nothing is known yet.
    #[must_use]
    pub fn new(words: &[u32]) -> Notes {
        let branches = words.iter().filter(|&&word| is_conditional(word));
        Notes {
            ways: branches.map(|_| Ways::default()).collect(),
        }
    }

    /// The ways of the `n`th conditional branch of the page.
    #[must_use]
    pub fn ways(&self, n: usize) -> Option<Ways> {
        self.ways.get(n).copied()
    }

    /// The words of the branches that were seen to go on, and of those that were seen to jump: what the translator takes. `words` are the
    /// page's.
    #[must_use]
    pub fn all_ways(&self, words: &[u32]) -> [Words; 2] {
        let [mut on, mut jumped] = [Words::NONE; 2];
        let branches = (0..).zip(words).filter(|&(_, &word)| is_conditional(word));
        for ((at, _), ways) in branches.zip(&self.ways) {
            if ways.on {
                on.add(at);
            }
            if ways.jumped {
                jumped.add(at);
            }
        }
        [on, jumped]
    }

    /// Notes ways of the `n`th conditional branch beside those that are known. Whether one is new.
    pub fn went(&mut self, n: usize, ways: Ways) -> bool {
        let Some(known) = self.ways.get_mut(n) else {
            return false;
        };
        let before = *known;
        known.on |= ways.on;
        known.jumped |= ways.jumped;
        *known != before
    }

    /// How many ways are known.
    #[must_use]
    pub fn known(&self) -> u32 {
        let known = |ways: &Ways| u32::from(ways.on) + u32::from(ways.jumped);
        self.ways.iter().map(known).sum()
    }

    /// The bytes to keep. If they are too many, the ways are left out.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let fits = 3 + self.ways.len().div_ceil(4) <= MOST_BYTES;
        let ways = if fits { &*self.ways } else { &[] };
        let mut to = Vec::with_capacity(3 + ways.len().div_ceil(4));
        to.push(FORM);
        to.extend((ways.len() as u16).to_le_bytes());
        to.extend(ways.chunks(4).map(|four| {
            four.iter().rev().fold(0, |bits, ways| {
                bits << 2 | u8::from(ways.jumped) << 1 | u8::from(ways.on)
            })
        }));
        to
    }

    /// What [`Notes::encode`] gave for the page with these words. `None` if it is of another form or damaged. Its ways are missing if they
    /// were left out or are another page's.
    #[must_use]
    pub fn decode(bytes: &[u8], words: &[u32]) -> Option<Notes> {
        let (&[FORM | BEFORE, low, high], rest) = bytes.split_first_chunk()? else {
            return None;
        };
        let known = usize::from(u16::from_le_bytes([low, high]));
        let bytes = rest.get(..known.div_ceil(4))?;
        let mut notes = Notes::new(words);
        if known == notes.ways.len() {
            for (four, bits) in notes.ways.chunks_mut(4).zip(bytes) {
                for (n, ways) in four.iter_mut().enumerate() {
                    let way = |at: usize| bits >> at & 1 != 0;
                    (ways.on, ways.jumped) = (way(2 * n), way(2 * n + 1));
                }
            }
        }
        Some(notes)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    const B_NE: u32 = 0x5400_0041;
    const CBZ: u32 = 0xb400_0040;
    const TBNZ: u32 = 0x3700_0040;
    const NOP: u32 = 0xd503_201f;

    /// Every ninth word is a conditional branch: 456 of them.
    fn page() -> Vec<u32> {
        let word = |n: usize| match n % 27 {
            0 => B_NE,
            9 => CBZ,
            18 => TBNZ,
            _ => NOP,
        };
        (0..4096).map(word).collect()
    }

    fn full(words: &[u32]) -> Notes {
        let mut notes = Notes::new(words);
        for n in 0..notes.ways.len() {
            let ways = Ways {
                on: n % 3 != 0,
                jumped: n % 5 == 0,
            };
            assert_eq!(notes.went(n, ways), ways != Ways::default());
            assert!(!notes.went(n, ways), "once is enough");
        }
        notes
    }

    #[test]
    fn conditional_branches_are_known_by_their_words() {
        let conditional = [
            B_NE,
            CBZ,
            TBNZ,
            0x3500_0000,
            0x3600_0000,
            0xb5ff_ffff,
            0xb7ff_ffff,
            0x5400_0010,
        ];
        assert!(conditional.into_iter().all(is_conditional));
        // B, BL, BR, RET, ADR, a load of a literal, ANDS.
        let others = [
            0x1400_0000,
            0x9400_0000,
            0xd61f_0000,
            0xd65f_03c0,
            0x1000_0000,
            0x5800_0000,
            0xf200_0000,
            NOP,
        ];
        assert!(!others.into_iter().any(is_conditional));
    }

    #[test]
    fn a_branch_says_how_far_it_jumps() {
        for (word, by) in [
            (0x1400_0002, Some(2)),
            (0x17ff_fffe, Some(-2)),
            (0x5400_0041, Some(2)),
            (0x54ff_ffc1, Some(-2)),
            (0xb5ff_ffa2, Some(-3)), // cbnz
            (0x3600_0042, Some(2)),  // tbz
            (0xb7ff_ffe2, Some(-1)), // tbnz of bit 63
            (0x9400_0002, None),     // bl
            (0xd65f_03c0, None),     // ret
            (0x9100_0484, None),     // add
        ] {
            assert_eq!(jumps_by(word), by, "{word:#x}");
        }
    }

    #[test]
    fn what_is_kept_comes_back() {
        let words = page();
        let notes = full(&words);
        let bytes = notes.encode();
        assert!(bytes.len() <= MOST_BYTES, "{}", bytes.len());
        assert_eq!(Notes::decode(&bytes, &words), Some(notes));
        let [on, jumped] = full(&words).all_ways(&words);
        for (n, at) in (0..4096).step_by(9).enumerate() {
            assert_eq!([on.has(at), jumped.has(at)], [n % 3 != 0, n % 5 == 0]);
        }
        assert!(!on.has(1) && !jumped.has(1));
        let empty = Notes::new(&words);
        assert_eq!(Notes::decode(&empty.encode(), &words), Some(empty));
    }

    #[test]
    fn too_many_ways_are_left_out() {
        // So many branches take 1,024 bytes.
        let words = vec![CBZ; 4096];
        let bytes = full(&words).encode();
        assert_eq!(Notes::decode(&bytes, &words), Some(Notes::new(&words)));
    }

    /// As bytes, and not as `encode` packs them today.
    #[test]
    fn what_beta_8_wrote_is_read() {
        let words = [B_NE, CBZ, NOP, TBNZ, B_NE, CBZ];
        let ways = [3, 5, 0, 0b00_11_10_01, 0b10];
        // Samples of a piece, no refusals, no calls and a caller.
        let more = [1, 7, 200, 0, 0, 1, 99, 0, 0];
        let notes = Notes::decode(&[&ways[..], &more].concat(), &words).unwrap();
        let known = [0, 1, 2, 3, 4].map(|n| notes.ways(n).map(|its| (its.on, its.jumped)));
        let were = [
            (true, false),
            (false, true),
            (true, true),
            (false, false),
            (false, true),
        ];
        assert_eq!(known, were.map(Some));
    }

    #[test]
    fn damaged_bytes_give_none_or_other_notes() {
        let words = page();
        let bytes = full(&words).encode();
        for len in 0..bytes.len() {
            assert_eq!(Notes::decode(&bytes[..len], &words), None, "{len}");
        }
        for at in 0..bytes.len() * 8 {
            let mut other = bytes.clone();
            other[at / 8] ^= 1 << (at % 8);
            if let Some(notes) = Notes::decode(&other, &words) {
                assert_eq!(notes.ways.len(), 456);
                assert!(notes.encode().len() <= MOST_BYTES);
            }
        }
        assert_eq!(Notes::decode(&[FORM + 1], &words), None);
    }
}
