//! Units that are made a second time, and compared.
//!
//! A new one is, at once: `checks::again`. One that is there may be of the translation file, where all that one run has made of a page is one
//! unit. Its parts lie one behind the other as they were made, and each ended where one before it began. So each part is
//! made again from the words that the page has now, and [compared](compare). What was known of the page as this start made one is
//! [written down](MADE), and with the same hints it has to be the same to the byte. The page may have had other words elsewhere then, and it
//! may be known as another page. What an earlier start knew, nobody knows any more, nor
//! what it read of memory: such a part is made with what it may have known. At a word that it has code for no other unit began then, though one
//! may now, so it is also made [without these](has). If it is another one then, that is no fault yet, but such parts are
//! counted and told of, as nobody has looked at them: [`Came::Unknown`].
//!
//! A unit that was never in the file is this start's. It has to be one of those that this start made, to [the byte](own), or it is wrong.
//!
//! Where the heap has little left the lists go, first the long one of what units were made with. From then on nobody knows that of all units, and one
//! that comes out as another is counted among those too. Where it has next to nothing left nothing is made a second time.
//!
//! Of a unit whose parts all came the same, the words it was made from and its entries have to be those of its parts, or more.
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::ops::Bound::{Excluded, Unbounded};
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering};

use cache::store::PageDigest;
use image::{Image, sha256};
use runtime::{Hints, Peek, Translate};
use unit::{Ctx, Reloc, Row, Unit, Words};

use crate::lock::Lock;

/// What comes of a part that is made again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Came {
    Same,
    /// Its instructions lie elsewhere.
    Elsewhere,
    /// They are the same, but not the code, from this byte of the unit on. It may be right: it was made by a table or a pointer that may
    /// say something else now, if that is true, or by an earlier start.
    Unknown(u32, bool),
    /// It isn't what is still known of, and this start has had to forget some that it made.
    Forgotten,
    /// It is another one from this byte of the unit on.
    Other(u32),
    /// All parts are the same, but one of them is made from this word, and the unit doesn't say so.
    Word(u32),
    /// The same, but the unit isn't entered at this word, or at an older part.
    Entry(u32),
}

/// Whether a unit is the part of another that begins at `base`.
fn compare(part: &Unit, all: &Unit, base: u32) -> Came {
    let first = all.side.partition_point(|row| row.host < base);
    let rows = &all.side[first..];
    let map = |unit: &Unit, row: &Row| row.map.index().and_then(|at| unit.maps.get(at)).cloned();
    let is_there = |(its, row): (&Row, &Row)| {
        let as_its = Row {
            host: its.host + base,
            map: row.map,
            ..*its
        };
        as_its == *row && map(part, its) == map(all, row)
    };
    let end = base + part.code.len() as u32;
    let is_all = rows.len() >= part.side.len() && part.side.iter().zip(rows).all(is_there);
    // If it goes on, whatever comes then has not been compared.
    let next = rows.get(part.side.len());
    let is_end = match next {
        Some(row) => row.host == end.next_multiple_of(GRAIN),
        None => all.code.len() == end as usize,
    };
    if !is_all || !is_end {
        return Came::Elsewhere;
    }

    let mut code = part.code.clone();
    for exit in &part.exits {
        // A branch to another part goes straight there.
        let its = all.exits.iter().find(|its| its.host == base + exit.host);
        let to = match its {
            Some(its) if its.target == exit.target => continue,
            Some(_) => None,
            None => {
                let mut entries = all.entries.iter();
                entries.find(|entry| i64::from(entry.word) * 4 == exit.target)
            }
        };
        let Some(to) = to else {
            return Came::Other(base + exit.host);
        };
        let distance = to.host.wrapping_sub(base + exit.host + 5);
        code[exit.host as usize + 1..][..4].copy_from_slice(&distance.to_le_bytes());
    }
    let there = &all.code[base as usize..end as usize];
    if let Some(at) = code.iter().zip(there).position(|(its, there)| its != there) {
        return Came::Other(base + at as u32);
    }
    let is_there = |reloc: &Reloc| all.relocs.contains(&moved(*reloc, base));
    let missing = part.relocs.iter().find(|&reloc| !is_there(reloc));
    missing.map_or(Came::Same, |_| Came::Other(base))
}

fn moved(reloc: Reloc, by: u32) -> Reloc {
    match reloc {
        Reloc::GuestPc { at, add } => Reloc::GuestPc { at: at + by, add },
        Reloc::Stub { at, id } => Reloc::Stub { at: at + by, id },
        Reloc::Known { at, id } => Reloc::Known { at: at + by, id },
        Reloc::Site { at } => Reloc::Site { at: at + by },
    }
}

/// Parts begin at multiples of this, with `int3` in between.
const GRAIN: u32 = 64;

/// Whether a part begins at this byte of a unit, as far as can be seen.
fn begins(all: &Unit, host: u32) -> bool {
    let before = &all.code[..host as usize];
    host == 0 || host.is_multiple_of(GRAIN) && before.ends_with(&[0xcc; 2])
}

/// The words that the part which begins at `base` has code for. When it was made, no other unit was known to begin at one of them, but for
/// the one that it was asked for: it would have ended there.
fn has(all: &Unit, base: u32) -> Words {
    let rows = all.side.iter().skip_while(|row| row.host < base);
    let its = rows.take_while(|row| row.host == base || !begins(all, row.host));
    let mut words = Words::NONE;
    its.for_each(|row| words.add(row.word));
    words
}

/// The words of the page that a part goes to by a branch out, and those of its unit's other parts, where such a branch goes straight. At each
/// where its maker knew of a unit it ended for that.
fn ended(all: &Unit, part: Range<u32>) -> Words {
    let mut words = Words::NONE;
    let exits = all.exits.iter().filter(|exit| part.contains(&exit.host));
    let targets = exits.filter_map(|exit| u32::try_from(exit.target / 4).ok());
    let inside = targets.filter(|&word| (word as usize) < Words::MOST);
    let others = all
        .entries
        .iter()
        .filter(|entry| !part.contains(&entry.host));
    inside.for_each(|word| words.add(word));
    others.for_each(|entry| words.add(entry.word));
    words
}

/// Which ways branches went, and which words end each unit: an idle vCPU makes units anew by that.
pub(crate) type Seen = ([Words; 2], Words);

/// What was known of a page as a unit of it was made: [`Hints`], as lists.
#[derive(Clone, PartialEq, Eq)]
struct Known {
    tagged: Vec<u16>,
    ends: Vec<u16>,
    splits: Vec<u16>,
    ways: Option<[Vec<u16>; 2]>,
}

impl Known {
    fn of(hints: &Hints<'_>) -> Known {
        let list = |words: &Words| {
            let all = (0..Words::MOST as u32).filter(|&word| words.has(word));
            all.map(|word| word as u16).collect::<Vec<_>>()
        };
        Known {
            tagged: hints.tagged.to_vec(),
            ends: list(hints.ends),
            splits: list(hints.splits),
            ways: hints.ways.map(|ways| ways.map(list)),
        }
    }
}

fn but_for(words: &Words, those: &Words) -> Words {
    let mut left = words.clone();
    let both = left.0.iter_mut().zip(&those.0);
    both.for_each(|(left, those)| *left &= !those);
    left
}

fn words(list: &[u16]) -> Words {
    let mut words = Words::NONE;
    list.iter().for_each(|&word| words.add(word.into()));
    words
}

/// By the page's words, the context and the word that a unit was asked for: each way that it was made.
type Made = BTreeMap<(PageDigest, Ctx, u32), Vec<Known>>;

/// The units that this start has made. When there are [`MOST`], or the heap has little left, all go.
static MADE: Lock<Made> = Lock::new(BTreeMap::new());
const MOST: usize = 1 << 14;

/// Whether nothing has gone from there yet.
static ARE_ALL: AtomicBool = AtomicBool::new(true);

pub(crate) fn forget() {
    // Said first: a vCPU that waits for the list finds it empty, and has to know by then that this says nothing.
    ARE_ALL.store(false, Ordering::Relaxed);
    MADE.lock().clear();
}

/// The same for what they were, to the byte.
pub(crate) fn forget_own() {
    IS_ALL_OWN.store(false, Ordering::Relaxed);
    *OWN.lock() = [const { BTreeSet::new() }; 2];
}

/// The next page behind `last`, of whatever words, for which a unit was made that was asked for at this word.
fn next(last: Option<PageDigest>, ctx: Ctx, word: u32) -> Option<(PageDigest, Vec<Known>)> {
    let made = MADE.lock();
    let from = last.map_or(Unbounded, |last| Excluded((last, ctx, word)));
    let mut others = made.range((from, Unbounded));
    let (key, known) = others.find(|(key, _)| (key.1, key.2) == (ctx, word))?;
    Some((key.0, known.clone()))
}

/// Notes that this start has made a unit, to the byte.
pub(crate) fn note_own(words: &[u32], unit: &Unit) {
    if let Ok(image) = Image::new(unit, words) {
        let mut own = OWN.lock();
        if own[0].len() == MOST_OWN {
            // Before anybody else gets the lock, as in `forget`.
            if !own[1].is_empty() {
                IS_ALL_OWN.store(false, Ordering::Relaxed);
            }
            own[1] = core::mem::take(&mut own[0]);
        }
        own[0].insert(sum(&image));
    }
}

/// Notes with what this start has made a unit.
pub(crate) fn note(words: &[u32], ctx: Ctx, entry: u32, hints: &Hints<'_>) {
    if MADE.lock().len() == MOST {
        forget();
    }
    let known = Known::of(hints);
    let mut made = MADE.lock();
    let ways = made.entry((PageDigest::of(words), ctx, entry)).or_default();
    if !ways.contains(&known) {
        ways.push(known);
    }
}

/// Of the bytes of each unit that this start has made: the last ones, and as many before them. An engine that makes code all the time fills one in some
/// ten seconds, and what runs is seldom older.
static OWN: Lock<[BTreeSet<[u8; 16]>; 2]> = Lock::new([const { BTreeSet::new() }; 2]);
const MOST_OWN: usize = 1 << 16;
/// Whether nothing has gone from there yet.
static IS_ALL_OWN: AtomicBool = AtomicBool::new(true);

fn sum(image: &Image) -> [u8; 16] {
    let digest = sha256::digest(image.bytes());
    core::array::from_fn(|at| digest[at])
}

/// Of a unit that was never in the translation file: it has to be one that this start has made, to the byte. It isn't made again for that.
/// The translator looks at words of the page that the unit doesn't depend on, as the one behind a call, which may be others now.
pub(crate) fn own(image: &Image) -> Came {
    let sum = sum(image);
    if OWN.lock().iter().any(|own| own.contains(&sum)) {
        Came::Same
    } else if IS_ALL_OWN.load(Ordering::Relaxed) {
        Came::Other(0)
    } else {
        Came::Forgotten
    }
}

/// Where the parts of a unit begin. `None`: there is no memory for them.
fn parts(all: &Unit) -> Option<Vec<u32>> {
    let begin = all.side.iter().filter(|row| begins(all, row.host));
    let mut parts = Vec::new();
    parts.try_reserve_exact(begin.clone().count()).ok()?;
    parts.extend(begin.map(|row| row.host));
    Some(parts)
}

/// Makes the parts of a unit of the translation file again. `now` are the words of its page that somebody has asked for, `tagged` those that have met tags.
/// `None`: there is no memory for as many.
pub(crate) fn make(
    all: &Unit,
    (page, ctx): (&[u32], Ctx),
    (now, tagged, ways): (&Words, &[u16], Option<&Seen>),
    (translator, peek): (&mut impl Translate, &mut dyn Peek),
) -> Option<Vec<Came>> {
    let parts = parts(all)?;
    let mut came = Vec::new();
    // And what may be wrong with the whole.
    came.try_reserve_exact(parts.len() + 2).ok()?;
    let digest = PageDigest::of(page);
    let mut before = Words::NONE;
    let mut first = Vec::new();
    let begin = |host: &u32| all.entries.iter().find(|entry| entry.host == *host);
    first.extend(parts.iter().map(|host| begin(host).map(|entry| entry.word)));
    let (mut used, mut entries) = (Words::NONE, BTreeMap::new());
    for (at, &host) in parts.iter().enumerate() {
        let end = parts.get(at + 1).copied().unwrap_or(u32::MAX);
        let guess = Guess::of(all, host..end, (&before, &first[at..], now), (tagged, ways));
        // It was asked for at one of the words that it is entered at, most often the first.
        let mut asked: Vec<_> = all.entries.iter().collect();
        asked.retain(|entry| (host..end).contains(&entry.host));
        asked.sort_unstable_by_key(|entry| entry.host);
        let mut its = Came::Elsewhere;
        for (at, entry) in asked.into_iter().enumerate() {
            let mut again = |hints: &Hints<'_>| {
                let (mut part, mut has_read) = (Unit::default(), HasRead(&mut *peek, false));
                translator.translate(page, entry.word, ctx, hints, &mut has_read, &mut part);
                match compare(&part, all, host) {
                    Came::Other(at) if has_read.1 => Came::Unknown(at, true),
                    Came::Same => {
                        let words = part.used.iter().cloned().flatten();
                        words.for_each(|word| used.add(word));
                        entries.extend(part.entries.iter().map(|its| (its.word, host + its.host)));
                        Came::Same
                    }
                    came => came,
                }
            };
            let mut came = as_known((digest, ctx, entry.word), &guess.own, &mut again);
            if came != Came::Same {
                came = guess.made(came, &mut again);
            }
            its = match (its, came) {
                (_, Came::Same) => came,
                (Came::Elsewhere, _) if at == 0 => came,
                _ => its,
            };
            if its == Came::Same {
                break;
            }
        }
        came.push(match its {
            Came::Other(_) if !ARE_ALL.load(Ordering::Relaxed) => Came::Forgotten,
            its => its,
        });
        first[at].into_iter().for_each(|word| before.add(word));
    }
    if came.iter().all(|came| *came == Came::Same) {
        // Of a part that isn't entered where it begins any more, nobody knows, so the unit may have more words, and entries further behind.
        let word = (0..page.len() as u32).find(|&word| used.has(word) && !all.uses(word));
        let is_there = |(&word, &host): (&u32, &u32)| {
            let mut its = all.entries.iter();
            its.any(|entry| entry.word == word && entry.host >= host)
        };
        let entry = entries.iter().find(|&(word, host)| !is_there((word, host)));
        came.extend(word.map(Came::Word));
        came.extend(entry.map(|(&word, _)| Came::Entry(word)));
    }
    Some(came)
}

/// Makes a part again as this start did, if it has made it, or one of the same words of another page: that one may have had other words
/// where this unit has none. `own` has the words at which no unit began that it knew of.
#[inline(never)]
fn as_known(
    (digest, ctx, word): (PageDigest, Ctx, u32),
    own: &Words,
    again: &mut dyn FnMut(&Hints<'_>) -> Came,
) -> Came {
    let mut again_as = |known: &Known| {
        let (ends, splits) = (but_for(&words(&known.ends), own), words(&known.splits));
        let ways = known.ways.as_ref();
        let ways = ways.map(|ways| [words(&ways[0]), words(&ways[1])]);
        let hints = Hints {
            tagged: &known.tagged,
            ends: &ends,
            splits: &splits,
            ways: ways.as_ref().map(|[on, to]| [on, to]),
        };
        again(&hints)
    };
    let known = MADE.lock().get(&(digest, ctx, word)).cloned();
    let mut came = Came::Elsewhere;
    for known in known.iter().flatten() {
        match again_as(known) {
            Came::Same => return Came::Same,
            other if came == Came::Elsewhere => came = other,
            _ => {}
        }
    }
    let Came::Other(_) = came else {
        return came;
    };
    let mut last = None;
    while let Some((page, known)) = next(last, ctx, word) {
        if known.iter().any(|known| again_as(known) == Came::Same) {
            return Came::Same;
        }
        last = Some(page);
    }
    came
}

/// What an earlier start may have known as it made a part.
struct Guess<'a> {
    /// The words that it has code for: no other unit began at one of them then, though one may now.
    own: Words,
    /// Where it says itself that it ended, of a page without units before, and of one with some.
    ends: [Words; 3],
    tagged: &'a [u16],
    ways: Option<&'a Seen>,
}

impl<'a> Guess<'a> {
    /// `before` are the words where the parts before this one begin, `later` those of this one and of the others, `now` where units begin now.
    ///
    /// Each of these lists takes 512 bytes. So they are in the heap, and what it takes to make them leaves the stack before the
    /// translator needs it.
    #[inline(never)]
    fn of(
        all: &Unit,
        part: Range<u32>,
        (before, later, now): (&Words, &[Option<u32>], &Words),
        (tagged, ways): (&'a [u16], Option<&'a Seen>),
    ) -> Box<Guess<'a>> {
        let own = has(all, part.start);
        let mut but = own.clone();
        later.iter().flatten().for_each(|&word| but.add(word));
        let ends = [
            but_for(&ended(all, part), &own),
            but_for(before, &own),
            but_for(now, &but),
        ];
        Box::new(Guess {
            own,
            ends,
            tagged,
            ways,
        })
    }

    /// Makes the part again with that. It `came` as something else with what this start knows.
    fn made(&self, came: Came, again: &mut dyn FnMut(&Hints<'_>) -> Came) -> Came {
        let ends = &self.ends;
        let those = |at: &usize| !ends[..*at].contains(&ends[*at]);
        let ends = || (0..ends.len()).filter(those).map(|at| &ends[at]);
        let tagged = &[self.tagged, &[]][..1 + usize::from(!self.tagged.is_empty())];
        let mut its = came;
        // By a vCPU that needed it, or by an idle one.
        let plain = (None, &Words::NONE);
        let anew = self.ways.map(|([on, to], splits)| (Some([on, to]), splits));
        for (ways, splits) in core::iter::once(plain).chain(anew) {
            for tagged in tagged {
                for ends in ends() {
                    let hints = Hints {
                        tagged,
                        ends,
                        splits,
                        ways,
                    };
                    its = match again(&hints) {
                        Came::Same => return Came::Same,
                        Came::Other(at) if its == Came::Elsewhere => Came::Unknown(at, false),
                        other if its == Came::Elsewhere => other,
                        _ => its,
                    };
                }
            }
        }
        its
    }
}

/// Whether a translator has asked what is in memory.
struct HasRead<'a>(&'a mut dyn Peek, bool);

impl Peek for HasRead<'_> {
    fn read(&mut self, at: i64, to: &mut [u8]) -> bool {
        self.1 = true;
        self.0.read(at, to)
    }

    fn pointer(&mut self, at: i64) -> Option<i64> {
        self.1 = true;
        self.0.pointer(at)
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use alloc::vec::Vec;

    use by_hand::Translator;
    use image::join;
    use runtime::NoPeek;
    use state::{Features, Plan};
    use unit::Ctx;

    use super::*;

    /// The lists for one test alone, as if nothing had gone from them yet: with `cargo test` all tests share them.
    fn lists() -> std::sync::MutexGuard<'static, ()> {
        static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let alone = ALONE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        forget();
        forget_own();
        ARE_ALL.store(true, Ordering::Relaxed);
        IS_ALL_OWN.store(true, Ordering::Relaxed);
        alone
    }

    #[test]
    fn a_part_that_goes_on_where_another_begins_now_is_the_same_only_if_it_is_so_to_its_end() {
        let page = [
            0x2a1f_03e0, // mov w0, wzr
            0x1400_0003, // b 4
            0xd503_201f, // nop
            0xd503_201f, // nop
            0x9100_0400, // add x0, x0, #1
            0xd65f_03c0, // ret
        ];
        let made = |word: u32, ends: &Words| {
            let hints = Hints {
                ends,
                ..Hints::NONE
            };
            let mut unit = Unit::default();
            let mut translator = Translator::new(Plan::new(Features::default()));
            assert!(translator.translate(&page, word, Ctx(0), &hints, &mut NoPeek, &mut unit));
            unit
        };
        let mut four = Words::NONE;
        four.add(4);
        // Nobody had asked for word 4 as the first was made. The second is newer, and what is entered there.
        let units = [made(0, &Words::NONE), made(4, &Words::NONE)];
        let images = units
            .each_ref()
            .map(|unit| Image::new(unit, &page).unwrap());
        for count in [1, 2] {
            let mut bytes = Vec::new();
            join(&images[..count], &mut bytes);
            let mut all: Vec<_> = Image::all_of(&Arc::new(bytes), 0).collect();
            assert_eq!(all.len(), 1);
            let all = all.remove(0).unit().unwrap();
            // With what is known now it ends in front of word 4. All of that is there, but not the end.
            let now = made(0, &four);
            assert!(now.code.len() < units[0].code.len());
            assert_eq!(compare(&now, &all, 0), Came::Elsewhere);
            // Its own code says that nobody knew.
            let behind = (units[0].code.len() as u32).next_multiple_of(GRAIN);
            let words =
                |base| -> Vec<u32> { (0..6).filter(|&word| has(&all, base).has(word)).collect() };
            assert_eq!(words(0), [0, 1, 4, 5]);
            assert_eq!(compare(&units[0], &all, 0), Came::Same);
            if count == 2 {
                assert!(begins(&all, behind));
                assert_eq!(words(behind), [4, 5]);
                assert_eq!(compare(&units[1], &all, behind), Came::Same);
            }
        }
    }

    #[test]
    fn a_unit_of_this_start_is_known_to_the_byte_and_any_other_is_wrong() {
        let _alone = lists();
        let page = [
            0xaa1e_03ed, // mov x13, x30
            0x9400_0002, // bl 3
            0xd503_201f, // nop, which says that the call comes back
            0xd65f_03c0, // ret
        ];
        let mut unit = Unit::default();
        let mut translator = Translator::new(Plan::new(Features::default()));
        assert!(translator.translate(&page, 0, Ctx(0), &Hints::NONE, &mut NoPeek, &mut unit));
        let made = |unit: &Unit| Image::new(unit, &page).unwrap();
        assert_eq!(own(&made(&unit)), Came::Other(0), "nobody made it");
        note_own(&page, &unit);
        assert_eq!(own(&made(&unit)), Came::Same);
        for at in 0..unit.code.len() {
            let mut wrong = unit.clone();
            wrong.code[at] ^= 1;
            // Some are no code of a unit any more.
            if let Ok(image) = Image::new(&wrong, &page) {
                assert_eq!(own(&image), Came::Other(0), "byte {at}");
            }
        }
        let mut wrong = unit.clone();
        wrong.side[0].word += 1;
        assert_eq!(own(&made(&wrong)), Came::Other(0));
    }

    #[test]
    fn a_unit_is_known_until_twice_as_many_as_a_list_has_were_made_behind_it() {
        let _alone = lists();
        let page = [0xd503_201f, 0xd65f_03c0]; // nop, ret
        let mut translator = Translator::new(Plan::new(Features::default()));
        let mut units = [0, 1].map(|word| {
            let mut unit = Unit::default();
            let hints = Hints::NONE;
            assert!(translator.translate(&page, word, Ctx(0), &hints, &mut NoPeek, &mut unit));
            unit
        });
        let [first, later] = &mut units;
        let image = Image::new(first, &page).unwrap();
        note_own(&page, first);
        let fill = |from: u128| {
            let mut own = OWN.lock();
            let left = (MOST_OWN - own[0].len()) as u128;
            own[0].extend((from..from + left).map(u128::to_le_bytes));
        };
        fill(0);
        note_own(&page, later);
        assert_eq!(own(&image), Came::Same, "it is in the older list");
        assert!(IS_ALL_OWN.load(Ordering::Relaxed));
        fill(1 << 32);
        note_own(&page, later);
        assert_eq!(own(&image), Came::Forgotten);
    }

    #[test]
    fn a_unit_is_not_wrong_for_whoever_looks_while_all_are_forgotten() {
        const ROUNDS: usize = 300;
        let _alone = lists();
        let page = [0xd503_201f, 0xd65f_03c0]; // nop, ret
        let mut unit = Unit::default();
        let mut translator = Translator::new(Plan::new(Features::default()));
        assert!(translator.translate(&page, 0, Ctx(0), &Hints::NONE, &mut NoPeek, &mut unit));
        let image = Image::new(&unit, &page).unwrap();
        let round = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..ROUNDS {
                    note_own(&page, &unit);
                    // So many that emptying the list takes a while.
                    OWN.lock()[0].extend((0..4096_u128).map(|other| other.to_le_bytes()));
                    IS_ALL_OWN.store(true, Ordering::Relaxed);
                    round.wait();
                    forget_own();
                    round.wait();
                }
            });
            let mut wrong = 0;
            for _ in 0..ROUNDS {
                round.wait();
                let came = core::iter::repeat_with(|| own(&image)).find(|came| *came != Came::Same);
                wrong += usize::from(came != Some(Came::Forgotten));
                round.wait();
            }
            assert_eq!(wrong, 0, "of {ROUNDS} looks");
        });
    }
}
