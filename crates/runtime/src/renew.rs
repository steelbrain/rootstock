//! Making a page's units once more, with what is known of how its code runs, for whoever has time for it.
use alloc::vec::Vec;
use core::ops::RangeInclusive;

use cache::Image;
use cache::store::{Kept, PageDigest};
use unit::notes::jumps_by;
use unit::{Ctx, Unit, Words};

use crate::{Hints, Peek, Translate};

/// A page whose units are to be made once more.
#[derive(Clone, Copy)]
pub struct Page<'a> {
    pub words: &'a [u32],
    pub va_page: u64,
    pub ctx: Ctx,
    /// As in [`Hints`].
    pub tagged: &'a [u16],
    /// As in [`Hints`].
    pub ways: &'a [Words; 2],
}

/// What came of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renewed {
    /// So many units stand for the page now, which can be entered wherever the old ones could.
    Units(usize),
    /// Nothing that is known changes any, so nothing was written.
    Same,
    /// The page has none.
    None,
    /// The translator asked for memory outside of the page, a table of a switch for one, which whoever has time for this can't
    /// read. The old ones were made with it, and stay.
    Outside,
    /// There was no room for them, or the translator made none. The old ones stay.
    Full,
    /// The old ones can't be read yet, so it isn't known which places they are entered at. They stay.
    Late,
}

/// Whether what was learned of a page is worth making its units once more: where they were made with so many known ways `before`, and there are
/// so many `now`. All of a page's units are made, however little is new, and a page that many programs use has some new way again and again. So
/// it is made with the first ones, and then each time that the number has a bit more.
#[must_use]
pub fn is_worth(before: u32, now: u32) -> bool {
    now.checked_ilog2() > before.checked_ilog2()
}

/// Makes the quick units that are kept of a page once more, and has the new ones take their places. `breathe` is called before each
/// is made.
pub fn renew(
    kept: &Kept<'_>,
    digest: PageDigest,
    page: &Page<'_>,
    translator: &mut impl Translate,
    breathe: &mut impl FnMut(),
) -> Renewed {
    let before = kept.units(digest, page.ctx);
    if !before.are_all {
        return Renewed::Late;
    }
    if before.list.is_empty() {
        return Renewed::None;
    }
    let mut old: Vec<&Image> = before.list.iter().collect();
    old.retain(|unit| unit.is_of(page.words));
    let [on, jumped] = page.ways;
    let is_known = |word: u32| on.has(word) != jumped.has(word);
    if !old.iter().any(|unit| own(unit).any(is_known)) {
        return Renewed::Same;
    }
    let mut entries: Vec<u32> = old.iter().flat_map(|unit| unit.entries()).collect();
    entries.sort_unstable();
    entries.dedup();
    // Those of the new ones.
    let mut there = Words::NONE;
    let (mut units, mut unit) = (Vec::new(), Unit::default());
    for &entry in &entries {
        if there.has(entry) {
            continue;
        }
        let mut ends = Words::NONE;
        let image = loop {
            breathe();
            crate::clear(&mut unit);
            let mut peek = Within {
                words: page.words,
                va_page: page.va_page,
                missed: false,
            };
            let hints = Hints {
                tagged: page.tagged,
                ends: &ends,
                splits: &Words::NONE,
                ways: Some([on, jumped]),
            };
            let is_made =
                translator.translate(page.words, entry, page.ctx, &hints, &mut peek, &mut unit);
            if peek.missed {
                return Renewed::Outside;
            }
            let image = is_made.then(|| Image::new(&unit, page.words));
            let Some(Ok(image)) = image else {
                return Renewed::Full;
            };
            // What it goes over without a way in there began another unit, so this one ended there. Those that it has ways into
            // are its own. And a loop that it comes to from outside stays whole, whoever began in the middle of it, or each turn
            // would pay for the border, in every start from now on.
            let loops: Vec<_> = turns(page.words, &image)
                .filter(|turn| !turn.contains(&entry))
                .collect();
            let source = image.view().notes().source;
            let begins = |&&word: &&u32| {
                let is_in_loop = || loops.iter().any(|turn| turn.contains(&word));
                let is_over = || source.uses(word) && image.entry(word).is_none();
                word != entry && !ends.has(word) && is_over() && !is_in_loop()
            };
            let others: Vec<u32> = entries.iter().filter(begins).copied().collect();
            if others.is_empty() {
                break image;
            }
            others.into_iter().for_each(|word| ends.add(word));
        };
        image.entries().for_each(|word| there.add(word));
        units.push(image);
    }
    breathe();
    if before.are(&units) {
        return Renewed::Same;
    }
    breathe();
    if kept.renew(digest, page.ctx, &before, &units) {
        Renewed::Units(units.len())
    } else {
        Renewed::Full
    }
}

/// The words that a unit was made from. For whoever goes over many of them: each [`Image::uses`] unpacks what is kept beside the code.
fn own(image: &Image) -> impl Iterator<Item = u32> + '_ {
    let ranges = image.view().notes().source.ranges();
    ranges.flat_map(|(start, end)| start..end)
}

/// For each branch backwards in a unit, the words from behind the one that it leads to, as far as itself.
fn turns(words: &[u32], image: &Image) -> impl Iterator<Item = RangeInclusive<u32>> {
    let source = image.view().notes().source;
    own(image).filter_map(move |word| {
        let to = word.checked_add_signed(jumps_by(*words.get(word as usize)?)?)?;
        (to < word && source.uses(to)).then_some(to + 1..=word)
    })
}

/// The page alone.
struct Within<'a> {
    words: &'a [u32],
    va_page: u64,
    /// It was asked for something else.
    missed: bool,
}

impl Peek for Within<'_> {
    fn read(&mut self, at: i64, to: &mut [u8]) -> bool {
        let bytes = 4 * self.words.len();
        let is_in = usize::try_from(at).is_ok_and(|at| at + to.len() <= bytes);
        self.missed |= !is_in;
        for (at, byte) in (at..).zip(to).filter(|_| is_in) {
            *byte = self.words[at as usize / 4].to_le_bytes()[at as usize % 4];
        }
        is_in
    }

    fn pointer(&mut self, at: i64) -> Option<i64> {
        let mut pointer = [0; 8];
        let is_in = self.read(at, &mut pointer);
        is_in.then(|| {
            u64::from_le_bytes(pointer)
                .wrapping_sub(self.va_page)
                .cast_signed()
        })
    }
}
