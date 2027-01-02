//! A translator that is told what is false wherever a unit is to be right all the same.
//!
//! A unit lists the words that it was made from. It is used again wherever these are the same, in this run and from the
//! translation file in later ones, and nobody notices when anything else changed that the translator has looked at: words
//! around the unit, the table of a `switch` and the pointer of a stub, and the [`Hints`]. So units are made here with others in
//! place of all of these. A program that runs right by true ones and not by these has a unit that depends on what it does
//! not list. It has to be a program with such code, and `cargo xtask programs run` has some.
use cache::PAGE;
use runtime::{Hints, Host, Peek, Reach, Translate, Undone};
use state::{Cpu, Vcpu};
use unit::{Ctx, Unit, Words};

/// How often a unit is made anew that lists a word which is none of its page's.
const TRIES: usize = 6;

/// See the module.
#[derive(Clone, Debug)]
pub struct Misled<T> {
    translator: T,
    random: Random,
}

impl<T: Translate> Misled<T> {
    /// The same `seed` makes the same units, if they are asked for in the same order.
    pub const fn new(translator: T, seed: u64) -> Misled<T> {
        let random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        Misled { translator, random }
    }
}

#[derive(Clone, Debug)]
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }

    fn below(&mut self, limit: usize) -> usize {
        self.next() as usize % limit.max(1)
    }

    /// Where units are said to begin: nowhere, at some of the places that are known, at others too, or as it is.
    fn ends(&mut self, known: &Words) -> Words {
        let mut ends = known.clone();
        let how = self.below(4);
        for all in &mut ends.0 {
            match how {
                0 => *all = 0,
                1 => *all &= self.next(),
                2 => *all |= self.next() & self.next() & self.next(),
                _ => {}
            }
        }
        ends
    }

    /// Which way branches are said to go: any.
    fn ways(&mut self) -> Words {
        let mut ways = Words::NONE;
        ways.0.iter_mut().for_each(|all| *all = self.next());
        ways
    }

    /// Where units are to end wherever that is, as at a breakpoint: at the places that are known, and seldom at others.
    fn splits(&mut self, known: &Words) -> Words {
        let mut splits = known.clone();
        if self.below(4) == 0 {
            for all in &mut splits.0 {
                *all |= self.next() & self.next() & self.next() & self.next();
            }
        }
        splits
    }

    /// Words that are said to have met tags: all that have, as a stub asks for a new unit until it is there, and some more.
    fn tagged(&mut self, known: &[u16], entry: u32) -> Vec<u16> {
        let more = (0..self.below(5)).map(|_| entry as usize + self.below(64));
        let more = more.filter_map(|word| u16::try_from(word).ok());
        let mut tagged: Vec<u16> = more.chain(known.iter().copied()).collect();
        tagged.sort_unstable();
        tagged.dedup();
        tagged.retain(|&word| u64::from(word) < PAGE / 4);
        tagged
    }

    /// A page with others in place of all words but `listed`: nothing, anything, or words of the page, for all or for one in eight.
    fn page(&mut self, words: &[u32], listed: &Words) -> Vec<u32> {
        let how = self.below(4);
        let mut other = |word: u32| match how {
            0 => 0,
            1 => self.next() as u32,
            3 if self.below(8) != 0 => word,
            _ => words[self.below(words.len())],
        };
        let all = (0..).zip(words);
        all.map(|(at, &word)| if listed.has(at) { word } else { other(word) })
            .collect()
    }
}

/// Memory as it is not: tables have entries in each other's places, or a little beside, and pointers lead elsewhere.
struct Liar<'a> {
    peek: &'a mut dyn Peek,
    random: &'a mut Random,
}

impl Peek for Liar<'_> {
    fn read(&mut self, at: i64, to: &mut [u8]) -> bool {
        let how = self.random.below(4);
        if how == 0 || !self.peek.read(at, to) {
            return false;
        }
        let count = to.len() / 4;
        for entry in 0..count {
            if self.random.below(3) != 0 {
                continue;
            }
            match how {
                1 => {
                    let other = self.random.below(count) * 4;
                    to.copy_within(other..other + 4, entry * 4);
                }
                2 => {
                    let by = 4 * self.random.below(9) as u8;
                    to[entry * 4] = to[entry * 4].wrapping_add(by);
                }
                _ => {}
            }
        }
        true
    }

    fn pointer(&mut self, at: i64) -> Option<i64> {
        let pointer = self.peek.pointer(at)?;
        match self.random.below(3) {
            0 => Some(pointer),
            1 => None,
            _ => Some(pointer + 4 * self.random.below(64) as i64 - 128),
        }
    }
}

fn listed(unit: &Unit) -> Words {
    let mut words = Words::NONE;
    let all = unit.used.iter().flat_map(Clone::clone);
    all.for_each(|word| words.add(word));
    words
}

impl<T: Translate> Translate for Misled<T> {
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        ctx: Ctx,
        hints: &Hints<'_>,
        peek: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool {
        let Misled { translator, random } = self;
        for _ in 0..TRIES {
            let (ends, tagged) = (random.ends(hints.ends), random.tagged(hints.tagged, entry));
            let ways = [random.ways(), random.ways()];
            let splits = random.splits(hints.splits);
            let hints = Hints {
                tagged: &tagged,
                ends: &ends,
                splits: &splits,
                ways: (random.below(4) != 0).then_some([&ways[0], &ways[1]]),
            };
            // The first time to see which words it lists by these hints. Then all others change.
            let mut made = |words: &[u32], random: &mut Random, out: &mut Unit| {
                *out = Unit::default();
                let mut liar = Liar { peek, random };
                translator.translate(words, entry, ctx, &hints, &mut liar, out)
            };
            if !made(words, random, out) {
                return false;
            }
            let others = random.page(words, &listed(out));
            if !made(&others, random, out) {
                return false;
            }
            // By what is false it may be another unit, and a true one still: if the words that it lists now are the page's.
            let is_the_pages = |at: u32| others.get(at as usize) == words.get(at as usize);
            let mut all = out.used.iter().flat_map(Clone::clone);
            if all.all(is_the_pages) {
                return true;
            }
        }
        *out = Unit::default();
        translator.translate(words, entry, ctx, hints, peek, out)
    }

    fn goes_on(&self, word: u32, ctx: Ctx) -> bool {
        self.translator.goes_on(word, ctx)
    }

    fn operate(&mut self, number: u16, cpu: &mut Cpu, word: u32) {
        self.translator.operate(number, cpu, word);
    }

    fn access(
        &mut self,
        number: u16,
        vcpu: &mut Vcpu,
        word: u32,
        host: &mut dyn Host,
    ) -> Result<(), Undone> {
        self.translator.access(number, vcpu, word, host)
    }

    fn reach(&mut self, vcpu: &Vcpu, word: u32) -> Option<Reach> {
        self.translator.reach(vcpu, word)
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use runtime::NoPeek;

    use super::*;

    /// Lists so many words from the entry on, but looks at one more, and notes all pages that it was given.
    struct Looks {
        listed: u32,
        pages: Vec<Vec<u32>>,
    }

    impl Translate for Looks {
        fn translate(
            &mut self,
            words: &[u32],
            entry: u32,
            _: Ctx,
            _: &Hints<'_>,
            _: &mut dyn Peek,
            out: &mut Unit,
        ) -> bool {
            let listed: Range<u32> = entry..entry + self.listed;
            // What a unit must not depend on, as it doesn't say so.
            out.code = words[listed.end as usize].to_le_bytes().to_vec();
            out.used = vec![listed];
            self.pages.push(words.to_vec());
            true
        }

        fn operate(&mut self, _: u16, _: &mut Cpu, _: u32) {}

        fn access(&mut self, _: u16, _: &mut Vcpu, _: u32, _: &mut dyn Host) -> Result<(), Undone> {
            Err(Undone::Unknown)
        }

        fn reach(&mut self, _: &Vcpu, _: u32) -> Option<Reach> {
            None
        }
    }

    #[test]
    fn a_unit_that_depends_on_a_word_that_it_does_not_list_becomes_another_one() {
        let words: Vec<u32> = (1000..2024).collect();
        let looks = Looks {
            listed: 3,
            pages: Vec::new(),
        };
        let mut misled = Misled::new(looks, 1);
        let mut others = 0;
        for _ in 0..40 {
            let mut unit = Unit::default();
            assert!(misled.translate(&words, 7, Ctx(0), &Hints::NONE, &mut NoPeek, &mut unit));
            others += u32::from(unit.code != words[10].to_le_bytes());
        }
        assert!(others > 20, "{others} of 40");
        for page in misled.translator.pages {
            assert_eq!(page[7..10], words[7..10]);
        }
    }
}
