//! The translation file while a machine runs: what it had at the start, what is translated now, on its way there, and what of that has
//! got there and can be read again.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::{self, Vec};
use core::array::from_fn;
use core::cmp::Reverse;
use core::hint::spin_loop;
use core::iter::once;
use core::mem::{replace, take};
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};

use regret::{Again, Bound};
use unit::{Ctx, Words};

use super::last::{self, Begins, Told, Wanted};
use super::ring::{Blocks, Placed, Ring};
use super::table::{self, Filter, Has, Merge, Rows, Shape, Step, Write};
use super::{
    ALIGN, Batch, File, Found, Given, IDENTITY, Identity, Index, Kind, LISTS, Late, Listing,
    MOST_RECORDS, Miss, Opened, PROFILES, PageDigest, Profile, Record, Region, Store, Written, bit,
    regions, translator, wanted,
};
use crate::lock::{Guard, Lock, Waits};
use crate::look::look;
use crate::{Image, REGION_PAGES};
use image::{block, join};

/// The file, and what is to be done with it.
pub trait Sink: File {
    /// Whether all that was handed over is done, or given up, so that the next may come.
    fn ready(&self) -> bool;

    /// Whether the writes of the last list are in the file. Good once it is [ready](Sink::ready).
    fn took(&self) -> bool {
        true
    }

    /// Has these done, one after the other. All offsets and lengths are multiples of [`ALIGN`].
    fn hand(&self, acts: Vec<Act>);

    /// Whether there is memory to spare. If not, nothing stays at hand and nothing new goes to the file.
    fn room(&self) -> bool {
        true
    }
}

/// Something to do with the file.
#[derive(Debug)]
pub enum Act {
    Write {
        to: usize,
        bytes: Vec<u8>,
    },
    /// These bytes are needed no more, and may read as zeros.
    GiveBack(Range<usize>),
    /// The host is to have these in its own memory soon.
    ReadAhead(Range<usize>),
}

/// The bytes of a batch. With what one more record adds it stays below a power of two, as the monitor's heap has only such
/// blocks.
const BATCH: usize = 7 << 17;
/// The bytes that go at once: they take a vCPU a fraction of a millisecond, which is how long an interrupt, or the program that needs
/// another unit, may have to wait for it. Fewer would waste more of the file, as a batch ends at a multiple of [`ALIGN`].
const PIECE: usize = 1 << 16;
/// So many pages that have to go are freed at once, by a vCPU that has something to do, and by one that hasn't. A page has some
/// twenty units, each a piece of memory, so that takes microseconds, and a tenth of a millisecond.
const FREED: usize = 4;
const FREED_AT_REST: usize = 64;
/// The two kinds of batches: of units, and of what is known of pages.
const UNITS: usize = 0;
const KNOWN: usize = 1;
/// So many blocks of the file are to be free at any time, 64 MiB, if it has many times as much: vCPUs that rest make this room, so that
/// one with work needn't. It writes as long as there are so many as [`LEAST`].
const SPARE: u64 = 16384;
const LEAST: u64 = 512;
/// Of the oldest batch the file reads so many blocks ahead of when they are looked at.
const NEXT: u64 = 256;
/// A vCPU saves so many pages of a batch that goes in one step: some 100 microseconds.
const SAVED: usize = 8;
/// A vCPU looks at so many batches in one step for what older translators have made.
const OLD: usize = 8;
/// So many pages are remembered whose units had no room on the way to the file, to be added once vCPUs rest.
const REFUSED: usize = 1 << 15;
/// What is known of a page, and units that were made with more care, stay in the file for so many starts that don't ask for them.
const STARTS: u32 = 100;
/// So much of the file's newest batches the host reads ahead at the start: those that nobody has noted yet whether a start [wants](last) them.
const AHEAD: usize = 4 << 30;
/// The host is told of so many pieces to read ahead with one list.
const AT_ONCE: usize = 48;
/// The table is read ahead as a whole if it is no longer than this. Of a longer one the note says which blocks, if there is one.
const TABLE: usize = 32 << 20;
/// What a run wants of the file counts for so many times as long as a page waits before it goes there: a minute.
const FIRST: u64 = 30;
/// Of so many pages it is known which words are [outdated](Kept::outdate).
const OUTDATED: usize = 4096;
/// Units for one word of a page, each made from other words. The digest does not tell them apart if the ARM
/// system had written to the page and code of it ran before the `IC`.
const FOR_A_WORD: usize = 4;

/// So many bytes of the file are read in about the time that it takes to make a unit.
const WORTH: usize = 16 << 10;

/// The most bytes of memory for each thing that is kept, as blocks of the monitor's heap.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    /// Units at hand. The page that was asked for longest ago goes first. One page takes half of it at most.
    pub at_hand: usize,
    /// Units on their way to the file, 0 if none is ever to go there. Half of it is held back, so that what a run makes of a
    /// page is not strewn over the file: that half is what a crash can cost, if no vCPU [rests](Kept::rest). The other is for
    /// what comes while a batch is written, and what comes then without room is not kept.
    pub waiting: usize,
    /// Where those are that went to the file last. The file's own table gets them when they take a quarter of it.
    pub index: usize,
    /// What is known of pages, at hand. While the machine rests somebody goes over all pages that have units, and asks for it of each. So
    /// half of it is to hold that of all pages: if it doesn't, each round pushes out what the next one asks for.
    pub profiles: usize,
    /// Units of several pages, at hand.
    pub regions: usize,
    /// The words that pages' units are entered at.
    pub entries: usize,
    /// Where the file has what, as its table says it.
    pub table: usize,
}

impl Room {
    /// Shares of `bytes`. A 32nd is left for the filter of the file's table.
    #[must_use]
    pub const fn of(bytes: usize) -> Room {
        Room {
            at_hand: bytes / 2 + bytes / 32,
            waiting: bytes / 8,
            index: bytes / 32,
            profiles: bytes / 16 + bytes / 32,
            regions: bytes / 16,
            entries: bytes / 16,
            table: bytes / 16,
        }
    }
}

/// Units of an earlier start, and the new ones for the next. All vCPUs share one.
pub struct Kept<'a> {
    file: &'a dyn Sink,
    /// Of its batches, with units and with what is known of pages.
    identities: [[u8; IDENTITY]; 2],
    begins: Begins,
    found: Found,
    store: Store,
    table: Rows,
    blocks: Blocks,
    /// [`Room::at_hand`].
    at_hand: usize,
    /// So many bytes on their way to the file stay here: [`Room::waiting`].
    held: usize,
    /// Batches from this place on are this run's.
    since: u64,
    /// The number of this start.
    start: u32,
    /// Before it, a vCPU that [rests](Kept::rest) finds nothing to hand over.
    next_rest: AtomicU64,
    /// So many blocks of the table are in use, written before what follows from it.
    wide: AtomicU64,
    /// What this run wants of the file at first, for the next one.
    wanted: Wanted,
    /// A vCPU has rested since the last one with work handed something over.
    rested: AtomicBool,
    /// Whoever saves goes on without what is late: [`Kept::wait_no_more`].
    hurries: AtomicBool,
    new: Lock<New>,
    /// So many rows wait for the table before they go there: [`Room::index`]. There may be so many at most.
    rows: usize,
    most_rows: usize,
    /// What had to go of [`New::at_hand`], and what the table has of [`New::newest`].
    going: Going<OfPage>,
    forgotten: Going<Vec<Record>>,
    unknown: Going<Option<Profile>>,
    parted: Going<Vec<Region>>,
    left: Going<Entries>,
}

/// Lists for pages that had to go. A half has thousands, and to free them all takes a vCPU some 10 milliseconds, so whoever
/// comes by frees a few.
struct Going<T> {
    any: AtomicBool,
    lists: Lock<Vec<Half<T>>>,
}

impl<T> Going<T> {
    const fn new(waits: Waits) -> Going<T> {
        Going {
            any: AtomicBool::new(false),
            lists: Lock::new(Vec::new(), waits),
        }
    }

    /// Takes what somebody finds that is to go. To be asked for before the lock is taken under which it is found.
    const fn gone(&self) -> Gone<'_, T> {
        Gone {
            lists: Vec::new(),
            to: self,
        }
    }

    /// Frees those of some `most` pages. Whether there were any.
    fn free(&self, most: usize) -> bool {
        if !self.any.load(Ordering::Relaxed) {
            return false;
        }
        let mut some = Vec::with_capacity(most);
        // The next one that comes by does it.
        let Some(mut lists) = self.lists.lock_soon() else {
            return false;
        };
        while some.len() < most
            && let Some(half) = lists.last_mut()
        {
            match half.pop_first() {
                Some(page) => some.push(page),
                None => drop(lists.pop()),
            }
        }
        self.any.store(!lists.is_empty(), Ordering::Relaxed);
        drop(lists);
        !some.is_empty()
    }

    /// Frees them all, as memory is short.
    fn free_all(&self) {
        let mut lists = self.lists.lock();
        let all = take(&mut *lists);
        self.any.store(false, Ordering::Relaxed);
        drop(lists);
        drop(all);
    }
}

/// What a vCPU has found that is to go.
struct Gone<'a, T> {
    lists: Vec<Half<T>>,
    to: &'a Going<T>,
}

impl<T> Drop for Gone<'_, T> {
    fn drop(&mut self) {
        self.lists.retain(|half| !half.is_empty());
        if !self.lists.is_empty() {
            let mut lists = self.to.lists.lock();
            lists.append(&mut self.lists);
            self.to.any.store(true, Ordering::Relaxed);
        }
        self.to.free(FREED);
    }
}

/// What came of the units that were asked for, since the start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    /// Those that were here, made in an earlier run or in this one.
    pub found: u64,
    /// Those that were not, and were made.
    pub made: u64,
    /// Of the latter, those that this run had before: they had to go, or another vCPU made them just then. `None` if there is no
    /// file: then nobody notes what this run has made. A monitor that counts says it by `regret`.
    pub again: Option<u64>,
    /// Units that did not go to the file, whether they were `made` just then, with more care, or of several pages: too many waited,
    /// there was no memory for them, or there were enough for the word, or the file has more of the page than may be at hand.
    pub lost: u64,
    /// Why units did not go there as they were made. Some of those go later, so these may be more than `lost`.
    pub why: Why,
    /// Units that were on their way to the file and are not in it, and pages of which something is known: the disk is full or fails, or there was
    /// no memory for what was to be written even as the machine ended.
    pub dropped: u64,
    /// How often what is known of a page did not go there, as too much waited.
    pub unnoted: u64,
    /// How often what the oldest batch had of a page was of use and left the file with it, as too much waited, or there was no memory
    /// to read it, or it was late as the machine ended. A page counts once for its units and once for what is known of it.
    pub left: u64,
    /// The blocks of the file that others took as the machine ended though it was late with what was there.
    pub unseen: u64,
    /// How often a page was read from the file.
    pub pages: u64,
    /// How often a page wasn't read, as too much had been read for the few units that were asked for.
    pub unread: u64,
    /// How often a page wasn't read, as what is wanted of it had been late just before.
    pub spared: u64,
    /// The bytes that the units at hand take: no more than these.
    pub at_hand: u64,
    /// So many blocks of the file's table were read, and the bytes that their rows take in memory.
    pub table: (u64, u64),
}

/// How many units did not go to the file for each reason. The first that is so counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Why {
    /// There were enough for the word.
    pub enough: u64,
    /// The file has more of the page than may be at hand.
    pub partly: u64,
    /// It isn't known yet whether the file has the same.
    pub late: u64,
    /// Too many waited.
    pub full: u64,
    /// The heap had no memory for it.
    pub memory: u64,
}

struct New {
    /// What is on its way to the file: units, and what is known of pages.
    batch: Batch,
    known: Batch,
    /// Where the file has what is not in its table yet, for each page in the order it came, and how many rows that is. The pages are
    /// [as the table knows them](super::salted).
    newest: Half<Vec<Record>>,
    rows: usize,
    /// From this place on batches have records that aren't noted, as there were too many. A start looks at them again.
    unnoted: Option<u64>,
    /// The records of the file's newest batches that no list there has yet.
    unlisted: Listing,
    /// The rows that are on their way to the table, and how many.
    merging: Arc<Half<Vec<Record>>>,
    leaves: usize,
    merge: Option<Merge>,
    /// The last list for the file was a merge's.
    merges: bool,
    /// The disk didn't take one of those, so this run tries no more.
    stuck: bool,
    /// The next list is to be a merge's, though a batch may be there.
    turn: bool,
    filter: Filter,
    ring: Ring,
    /// The words that [`Kept::outdate`] was told of: of no use is what lies in the file before this place and was made from one.
    outdated: BTreeMap<Page, Vec<(u32, u64)>>,
    /// The pages of those that were outdated while a batch was on its way, whose place isn't known yet. A run has very many others.
    unplaced: BTreeSet<Page>,
    /// That of the next record: [`Place::age`].
    age: u32,
    /// What was there of `batch` and `known` by their ages at the last mark but one, and at the last with its time: [`Kept::rest`].
    old: [u64; 2],
    mark: (u64, [u64; 2]),
    /// A vCPU is handing a batch over, or has the oldest one go.
    busy: bool,
    /// What is between here and the file.
    leaving: Option<Leaving>,
    /// What is to leave the file next, if part of it was looked at.
    oldest: Option<Oldest>,
    /// The last that was done for the file was to make room there.
    freed: bool,
    /// Whether there may be units of older translators that nobody has looked for in this run.
    has_old: bool,
    /// The pages of units that aren't on their way to the file, as they had no room or as nobody knew yet what the file has of the page, and how many.
    refused: BTreeMap<Page, Refused>,
    /// The pages of which nobody knew what is known in the file when somebody asked. That stays there: what this run writes would take its place.
    unsure: BTreeSet<Page>,
    /// The pages that went to the file once more, as an old batch of theirs left it: [`UNITS`], and [`KNOWN`].
    again: [BTreeSet<Page>; 2],
    /// The units read from the file, and those made in this run.
    at_hand: Halves<OfPage>,
    /// What is known of pages, by the file or by this run, or that it is nothing.
    profiles: Halves<Option<Profile>>,
    /// Units of several pages, under each of these.
    regions: Halves<Vec<Region>>,
    /// The words that a page's units are entered at, of this run and in the file, for those pages of which all are known. So whoever makes
    /// a unit needn't read the others for it, and whoever makes the first for a word doesn't look for one.
    entries: Halves<Entries>,
    /// Pages of which the file has more than may be at hand. It gets nothing more for them: what is not at hand would be
    /// added again at every start.
    partly: BTreeSet<Page>,
    most_waiting: usize,
    /// The bytes that were read of the file's units, less what those that vCPUs asked for since are [`worth`]. While it is more than may
    /// be at hand the file isn't read: it goes to and fro then, as a page is larger than its room, or several push each other out, and each
    /// would be read again for every unit.
    owed: usize,
    tally: Tally,
}

/// Units of a page that aren't on their way to the file.
#[derive(Default)]
struct Refused {
    count: u64,
    /// The file had some of the page when one of them was made, and nobody knew which.
    was_late: bool,
    /// There was no memory for a look at what the file has of the page.
    was_short: bool,
}

/// The oldest batch, which is about to leave the file.
struct Oldest {
    index: Index,
    place: u64,
    end: u64,
    /// [`UNITS`] or [`KNOWN`]. None: it is of another translator.
    which: Option<usize>,
    /// So many of its records were looked at.
    seen: usize,
    /// There was no memory for the page that comes next.
    was_short: bool,
}

/// Who hands something over.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Who {
    /// A vCPU with nothing else to do.
    Rests,
    /// One with work. It doesn't read the file for this, which may take as long as a disk does.
    Works,
}

/// A batch that was handed over, but may not be in the file yet.
struct Leaving {
    batch: Arc<Batch>,
    /// Where it will be, once it has a place there.
    place: Option<u64>,
    records: Vec<Record>,
}

/// What there is of a page that isn't at hand.
struct Sources {
    /// Its records, of units or of what is known of it, the newest last.
    records: Vec<Record>,
    /// The table's aren't among them yet.
    is_late: bool,
    /// Batches before this place have left.
    first: u64,
    /// The units that are on their way, the newest last, and whether they were made with more care. The first has this age.
    waiting: Vec<(Image, bool)>,
    age: u32,
    /// There was no memory for all of these, so some are missing.
    is_short: bool,
    /// The quick ones in the file count no more.
    anew: bool,
    /// What is known of it, if that is on its way.
    profile: Option<Profile>,
    /// The same of units of several pages that are entered in it, the newest last.
    regions: Vec<Region>,
    outdated: Vec<(u32, u64)>,
}

pub(super) type Page = (PageDigest, Ctx);
pub(super) type Half<T> = BTreeMap<Page, T>;

/// Lists for pages: of those asked for lately, and before that. When the first half is full, the other goes, and it becomes
/// the other.
struct Halves<T> {
    of: [Half<T>; 2],
    /// The bytes that the first half takes, and those that the other took when it was the first.
    bytes: usize,
    before: usize,
    /// How many both may take.
    most: usize,
    /// The pages that have gone as there was too much.
    gone: u64,
    bound: Bound,
}

/// What there is of a page.
trait List {
    /// The bytes that it takes. None: there is no memory to tell.
    fn size(&self) -> Option<usize>;
    /// The entries of its units.
    fn made(&self) -> impl Iterator<Item = Made>;
}

impl List for OfPage {
    fn size(&self) -> Option<usize> {
        Some(taken(&self.places)? + block(&*self.unread))
    }
    fn made(&self) -> impl Iterator<Item = Made> {
        self.places.iter().map(|place| place.made)
    }
}

/// The words that units of a page are entered at, sorted. A word stays if its unit goes: then it is looked for in vain, as it was before.
#[derive(Default)]
struct Entries(Vec<u16>);

impl Entries {
    fn has(&self, word: u16) -> bool {
        self.0.binary_search(&word).is_ok()
    }

    fn tell(&self, to: &mut Words) {
        self.0.iter().for_each(|&word| to.add(word.into()));
    }

    /// False: there is no memory for all of them.
    fn add(&mut self, words: impl IntoIterator<Item = u16>) -> bool {
        words.into_iter().all(|word| {
            let Err(at) = self.0.binary_search(&word) else {
                return true;
            };
            let has_room = self.0.try_reserve(1).is_ok();
            if has_room {
                self.0.insert(at, word);
            }
            has_room
        })
    }
}

impl List for Entries {
    fn size(&self) -> Option<usize> {
        Some(NODE + block(&*self.0))
    }
    fn made(&self) -> impl Iterator<Item = Made> {
        once((0, 0))
    }
}

impl List for Option<Profile> {
    fn size(&self) -> Option<usize> {
        // With the two counts.
        let its = |profile: &Profile| 16 + block(profile.bytes());
        Some(NODE + self.as_ref().map_or(0, its))
    }
    fn made(&self) -> impl Iterator<Item = Made> {
        self.iter().map(|_| (0, 0))
    }
}

/// Of units of several pages it counts what is one page's share.
impl List for Vec<Region> {
    fn size(&self) -> Option<usize> {
        Some(self.iter().map(share).sum())
    }
    fn made(&self) -> impl Iterator<Item = Made> {
        self.iter()
            .map(|region| (regions::entry(region).unwrap_or(0) as u16, 0))
    }
}

/// What one page's share is of a unit of several.
fn share(region: &Region) -> usize {
    (block(region.1.bytes()) + block(&*region.0)) / region.0.len().max(1) + NODE
}

/// A hash of an entry of a unit of a page.
pub(super) fn named((page, ctx): &Page, (word, made): Made) -> u64 {
    let entry = u64::from(word) << 32 | u64::from(made);
    regret::hash(&[page.0, ctx.0.into(), entry])
}

/// What a page takes in a tree, whose nodes may be half empty.
pub(super) const NODE: usize = 128;
/// What a row takes that waits for the table: mostly it is a page's only one.
const WAITS: usize = NODE + 2 * size_of::<Record>();

impl<T: List> Halves<T> {
    const fn new(bound: Bound, most: usize) -> Halves<T> {
        Halves {
            of: [BTreeMap::new(), BTreeMap::new()],
            bytes: 0,
            before: 0,
            most,
            gone: 0,
            bound,
        }
    }

    /// Tells what goes, if that is counted.
    fn tell<'a>(&self, pages: impl IntoIterator<Item = (&'a Page, &'a T)>)
    where
        T: 'a,
    {
        if !regret::ON {
            return;
        }
        for (page, list) in pages {
            for made in list.made() {
                regret::thrown(self.bound, named(page, made));
            }
        }
    }

    /// The list of a page, which it now has been asked for lately. What had to go is put in `gone`, for the caller to drop
    /// when it no longer has the lock. If there is no memory to tell its size, it goes, and so does one that is too large for a
    /// half by itself.
    fn get(&mut self, page: &Page, gone: &mut Vec<Half<T>>) -> Option<&mut T> {
        // It is in one of them at most, and mostly in the first. All vCPUs want the lock that this is under, so that one is looked through once.
        let halves = match look(self, |halves| halves.of[0].get_mut(page)) {
            Ok(list) => return Some(list),
            Err(halves) => halves,
        };
        let (page, list) = halves.of[1].remove_entry(page)?;
        let size = list.size()?;
        if size > halves.most / 2 {
            halves.gone += 1;
            halves.tell([(&page, &list)]);
            gone.push(BTreeMap::from([(page, list)]));
            return None;
        }
        halves.grow(size, gone);
        Some(halves.of[0].entry(page).or_insert(list))
    }

    /// Makes room for that many bytes more in the first half.
    fn grow(&mut self, bytes: usize, gone: &mut Vec<Half<T>>) {
        self.bytes += bytes;
        regret::filled(
            self.bound,
            (self.bytes + self.before) as u64,
            self.most as u64,
        );
        if self.bytes > self.most / 2 {
            self.tell(&self.of[1]);
            self.before = self.bytes - bytes;
            self.bytes = bytes;
            let [lately, before] = &mut self.of;
            self.gone += before.len() as u64;
            gone.push(replace(before, take(lately)));
        }
    }

    /// Has the list of a page go. Its bytes count until its half goes.
    fn remove(&mut self, page: &Page, gone: &mut Vec<Half<T>>) {
        for half in &mut self.of {
            let its = half.remove_entry(page);
            gone.extend(its.map(|its| BTreeMap::from([its])));
        }
    }

    /// Has all go.
    fn clear(&mut self, gone: &mut Vec<Half<T>>) {
        self.tell(self.of.iter().flatten());
        (self.bytes, self.before) = (0, 0);
        gone.extend(self.of.each_mut().map(take));
    }
}

/// A word of an entry, and the number for the words a unit was made from.
type Made = (u16, u32);

/// Where a unit is. A page's are sorted by the word, with a place for each entry, and those for one word have
/// the newest first: it was made because the others did not do. But first of all is the one that was made with more care.
#[derive(Clone)]
struct Place {
    made: Made,
    /// Of two, the one made later has more.
    age: u32,
    /// It was made with more care, and comes before those that weren't. A word has one at most.
    optimized: bool,
    unit: Image,
}

/// What is at hand of a page.
#[derive(Default)]
struct OfPage {
    places: Vec<Place>,
    /// The records of units in the file that no word that was asked for is an entry of, with the ages of their first units. The newest
    /// is the last.
    unread: Vec<(u32, Record)>,
    /// Some of those are no longer in the file, or there may be more that nobody has read yet, so it is to be looked for there anew.
    is_old: bool,
    /// Units of some records are missing: those had left the file or were damaged, or there was no memory.
    lacks: bool,
    /// What the disk had not brought when somebody looked: records, by [`Record::order`], and `None` for what says which there are.
    away: Vec<(Option<(u32, u32)>, Away)>,
}

/// Something that came late. A disk may take half a second, and as many units of a page may be made in that time as it has entries: each
/// would look for the same record, which costs more than to make it. So the longer it is on its way, the longer nobody asks again.
#[derive(Clone, Copy)]
struct Away {
    /// In microseconds: when it was late first, and from when on it is worth to ask.
    since: u64,
    next: u64,
}

/// So many microseconds at the least are between two looks for the same, and else this part of the time it has taken by then: whoever finds it
/// does so that much later than it was there.
const AGAIN: u64 = 200;
const OF_ITS_TIME: u64 = 8;

impl Away {
    /// What was late `before` is so now as well.
    fn again(before: Option<Away>, now: u64) -> Away {
        // If nobody has asked for long it may have come and gone since, and nobody knows how long it takes this time.
        let is_same = |its: &Away| now < its.next + AGAIN.max(its.next - its.since);
        let since = before.filter(is_same).map_or(now, |its| its.since);
        let next = now + AGAIN.max((now - since) / OF_ITS_TIME);
        Away { since, next }
    }
}

/// Any word: see [`bit`].
const ALL: u64 = u64::MAX;
/// So many units of a record are told apart by their ages.
const OF_RECORD: u32 = 1 << 16;

impl OfPage {
    /// The places for a word.
    fn at(&self, word: u16) -> OfWord {
        let places = &self.places;
        let mut places = places[places.partition_point(|place| place.made.0 < word)..].iter();
        from_fn(|_| places.next().filter(|place| place.made.0 == word).cloned())
    }

    /// The records that may have units entered at one of these [words](bit).
    fn wanted(&self, words: u64) -> Vec<(u32, Record)> {
        let unread = self.unread.iter();
        unread
            .filter(|(_, record)| record.entries & words != 0)
            .copied()
            .collect()
    }

    /// Whether this was late, and it is too early to ask for it again. `None`: which records there are.
    fn is_away(&self, what: Option<&Record>, now: Option<u64>) -> bool {
        let what = what.map(Record::order);
        let mut away = self.away.iter();
        now.is_some_and(|now| away.any(|(its, away)| *its == what && now < away.next))
    }

    /// Notes what came of a look for these. The records that are still unread were late, if `is_late` says so.
    fn looked(&mut self, asked: &[(u32, Record)], is_late: bool, now: Option<u64>) {
        if !is_late && self.away.is_empty() {
            return;
        }
        let unread: BTreeSet<_> = self.unread.iter().map(|(_, its)| its.order()).collect();
        let is_unread = |its: &(u32, u32)| unread.contains(its);
        self.away
            .retain(|(its, _)| its.as_ref().is_none_or(is_unread));
        let asked = asked.iter().map(|(_, record)| record.order());
        for its in asked.filter(|its| is_late && is_unread(its)) {
            self.late(Some(its), now);
        }
    }

    /// This is late now.
    fn late(&mut self, what: Option<(u32, u32)>, now: Option<u64>) {
        let Some(now) = now else { return };
        let mut away = self.away.iter_mut();
        if let Some((_, its)) = away.find(|(its, _)| *its == what) {
            *its = Away::again(Some(*its), now);
        } else if self.away.try_reserve(1).is_ok() {
            self.away.push((what, Away::again(None, now)));
        }
    }

    /// Adds the units that were read from its records, but for those that another vCPU has added meanwhile. Returns the bytes they take.
    /// `outdated`: see [`New::outdated`].
    fn put(&mut self, read: &[Read], outdated: &[(u32, u64)]) -> usize {
        let (mut bytes, mut found) = (0, take(&mut self.places));
        for Read { record, units } in read {
            let its = |other: &(u32, Record)| other.1.order() == record.order();
            let Some(at) = self.unread.iter().position(its) else {
                continue;
            };
            self.unread.remove(at);
            self.lacks |= units.is_empty();
            let place = u64::from(record.batch);
            let is_old = |unit: &Image| {
                let mut outdated = outdated.iter();
                outdated.any(|&(word, before)| place < before && unit.uses(word))
            };
            let optimized = record.kind() == Some(Kind::Optimized);
            // The newest first, if there is no memory for all.
            for (unit, age) in units.iter().rev().filter(|(unit, _)| !is_old(unit)) {
                let places = places_of(unit, *age, optimized);
                if found.try_reserve(places.len()).is_err() {
                    self.lacks = true;
                    continue;
                }
                bytes += 2 * places.len() * size_of::<Place>();
                found.extend(places);
            }
            bytes += units
                .first()
                .map_or(0, |(unit, _)| block(unit.record().as_slice()));
        }
        settle(&mut found);
        self.places = found;
        bytes
    }
}

/// The units of a record, with their ages. None, if it isn't as it was written.
struct Read {
    record: Record,
    units: Vec<(Image, u32)>,
}

/// The bytes that may be read of the file for a unit, at the least its own.
fn worth(unit: &Image) -> usize {
    WORTH.max(unit.bytes().len())
}

/// The bytes of the file that were read for these.
fn bytes_of(read: &[Read]) -> usize {
    read.iter().map(|read| read.record.range().len()).sum()
}

/// Puts the places of a page in their order, without those that are never found.
fn settle(places: &mut Vec<Place>) {
    // What the file has counts where this run has made the same meanwhile, as that was late.
    let is_of_file = |place: &Place| place.age < NEW && !place.optimized;
    if places.iter().any(is_of_file) && places.iter().any(|place| place.age >= NEW) {
        let its = places.iter().filter(|place| is_of_file(place));
        let its: BTreeSet<Made> = its.map(|place| place.made).collect();
        places.retain(|place| place.age < NEW || place.optimized || !its.contains(&place.made));
    }
    places.sort_unstable_by_key(|place| (place.made.0, !place.optimized, Reverse(place.age)));
    let mut last = None;
    let mut others = [0; FOR_A_WORD];
    let mut count = 0;
    places.retain(|place| {
        let (word, made) = place.made;
        let is_first = last.replace((word, place.optimized)) != Some((word, place.optimized));
        if is_first {
            count = 0;
        }
        if place.optimized {
            return is_first;
        }
        let is_new = count < FOR_A_WORD && !others[..count].contains(&made);
        if is_new {
            others[count] = made;
            count += 1;
        }
        is_new
    });
}

/// The age of the first unit that this run makes. Those read from the file have less.
const NEW: u32 = 1 << 31;

/// What there is of a page: [`Kept::all`].
pub struct All(vec::IntoIter<Image>);

impl All {
    /// The next few that are made from these words of the page. None: that was all.
    pub fn some(&mut self, words: &[u32]) -> Vec<Image> {
        /// So many, or so many bytes, are for one taking of the cache's lock.
        const UNITS: usize = 32;
        const BYTES: usize = 128 << 10;
        let mut bytes = 0;
        let mut units = Vec::with_capacity(UNITS.min(self.0.len()));
        while units.len() < UNITS
            && bytes < BYTES
            && let Some(unit) = self.0.next()
        {
            if unit.is_of(words) {
                bytes += unit.bytes().len();
                units.push(unit);
            }
        }
        units
    }
}

/// The quick units of a page: [`Kept::units`].
pub struct Units {
    /// The newest first.
    pub list: Vec<Image>,
    /// Whether these are all. If not there are none here: some come from a disk now, or there was no memory for all.
    pub are_all: bool,
    /// What was made later has this age, or more.
    end: u32,
}

impl Units {
    /// Whether these are the same, or would be the same record in the file, so that [`Kept::renew`] would change nothing.
    #[must_use]
    pub fn are(&self, units: &[Image]) -> bool {
        let is_there = |unit: &Image| self.list.iter().any(|its| its.bytes() == unit.bytes());
        if self.list.len() == units.len() && units.iter().all(is_there) {
            return true;
        }
        let Some((first, others)) = self.list.split_first() else {
            return false;
        };
        let is_one = others
            .iter()
            .all(|unit| Arc::ptr_eq(unit.record(), first.record()));
        is_one && {
            // As the batch gets them.
            let units: Vec<Image> = units.iter().rev().cloned().collect();
            let mut bytes = Vec::new();
            join(&units, &mut bytes);
            bytes == **first.record()
        }
    }
}

/// Those for one word.
type OfWord = [Option<Place>; FOR_A_WORD + 1];

impl New {
    /// What is at hand of a page. None: the file is to be read for it first.
    fn page(&mut self, page: &Page, gone: &mut Vec<Half<OfPage>>) -> Option<&mut OfPage> {
        self.at_hand.get(page, gone)
    }

    /// Adds what was read of a page's records. False: the page isn't at hand any more, or has more than may be now, and goes.
    fn put(
        &mut self,
        page: &Page,
        read: &[Read],
        gone: &mut Vec<Half<OfPage>>,
        since: u64,
    ) -> bool {
        if regret::ON {
            // They were read at once.
            let mut since = Some(since);
            let units = read.iter().flat_map(|read| &read.units);
            for place in units.flat_map(|(unit, age)| places_of(unit, *age, false)) {
                let again = regret::needed(Bound::AtHand, named(page, place.made));
                if let Some(since) = since.take() {
                    again.took(since);
                }
            }
        }
        let half = self.at_hand.most / 2;
        let left = half.saturating_sub(self.at_hand.bytes);
        let Some(its) = self.at_hand.get(page, gone) else {
            return false;
        };
        let outdated = self.outdated.get(page).map_or(&[][..], |its| its);
        let bytes = its.put(read, outdated);
        if bytes > left && its.size().is_none_or(|size| size > half) {
            let its = self.at_hand.of[0].remove_entry(page);
            gone.extend(its.map(|its| BTreeMap::from([its])));
            return false;
        }
        self.at_hand.grow(bytes, gone);
        true
    }

    /// Notes what is known of a page, or that nothing is.
    fn know(
        &mut self,
        page: &Page,
        profile: Option<Profile>,
        gone: &mut Vec<Half<Option<Profile>>>,
    ) {
        let bytes = profile.size().unwrap_or(0);
        // What was there counts until its half goes.
        self.profiles.of[1].remove(page);
        self.profiles.grow(bytes, gone);
        self.profiles.of[0].insert(*page, profile);
    }

    /// Adds to `to` the words that the units of a page at hand are entered at, and lists them if no others are [known](New::entries).
    fn tell(
        &mut self,
        page: &Page,
        to: &mut Words,
        gone: &mut Vec<Half<OfPage>>,
        left: &mut Vec<Half<Entries>>,
    ) {
        let Some(its) = self.page(page, gone) else {
            return;
        };
        let words = || its.places.iter().map(|place| place.made.0);
        words().for_each(|word| to.add(word.into()));
        let are_all = !its.is_old && !its.lacks && its.unread.is_empty();
        let mut entries = Entries::default();
        if are_all && entries.add(words()) {
            // Another vCPU may have been quicker.
            self.entries.remove(page, left);
            self.entries.grow(entries.size().unwrap_or(0), left);
            self.entries.of[0].insert(*page, entries);
        }
    }

    /// Notes that units of a page are entered at these words, if the others are [known](New::entries).
    fn entered(
        &mut self,
        page: &Page,
        words: impl IntoIterator<Item = u16>,
        left: &mut Vec<Half<Entries>>,
    ) {
        let Some(its) = self.entries.get(page, left) else {
            return;
        };
        let before = its.size().unwrap_or(0);
        if its.add(words) {
            let more = its.size().unwrap_or(0).saturating_sub(before);
            self.entries.grow(more, left);
        } else {
            self.entries.remove(page, left);
        }
    }

    /// [`UNITS`], or [`KNOWN`].
    fn batch_of(&mut self, which: usize) -> &mut Batch {
        if which == UNITS {
            &mut self.batch
        } else {
            &mut self.known
        }
    }

    /// Notes that what was handed over is in the file, if it is. What is returned takes long to free: once the lock is given back.
    fn settle(&mut self, file: &dyn Sink, most: usize) -> Option<Leaving> {
        let is_ready = (self.merges || self.leaving.is_some()) && file.ready();
        if self.merges && is_ready {
            self.merges = false;
            if !file.took() {
                (self.merge, self.stuck) = (None, true);
            }
        }
        let is_there = |its: &mut Leaving| its.place.is_some() && is_ready;
        let mut leaving = self.leaving.take_if(is_there)?;
        self.settle_outdated(leaving.place.unwrap_or(0) + 1);
        if file.took() {
            self.note(&leaving.records, most);
            let records = leaving.records.iter();
            records.for_each(|record| self.unlisted.add(record));
        } else {
            self.tally.dropped += leaving.batch.count();
        }
        leaving.records = Vec::new();
        Some(leaving)
    }

    /// Notes where records are that the table doesn't have. If there are more than `most`, which only a disk brings about that takes
    /// nothing, they aren't found until the next start.
    fn note(&mut self, records: &[Record], most: usize) {
        for record in records {
            if self.leaves + self.rows >= most {
                self.unnoted.get_or_insert(record.batch.into());
                regret::thrown(Bound::Added, named(&record.key(), (0, 0)));
                continue;
            }
            self.rows += 1;
            self.newest.entry(record.key()).or_default().push(*record);
        }
    }

    /// The next merge, if one is due.
    fn begin(&mut self, least: usize, shape: Shape) -> Option<Merge> {
        if self.stuck || self.rows < least {
            return None;
        }
        let count = take(&mut self.rows);
        self.leaves = count;
        self.merging = Arc::new(take(&mut self.newest));
        let to = self.unnoted.unwrap_or(self.ring.end());
        let has = self.ring.has();
        Some(Merge::new(self.merging.clone(), count, to, shape, has))
    }

    /// Whether rows are on their way to the table, or enough wait for that.
    const fn has_merge(&self, least: usize) -> bool {
        self.merge.is_some() || !self.stuck && self.rows >= least
    }

    /// What was outdated while a batch was on its way: that one is before this place.
    fn settle_outdated(&mut self, end: u64) {
        for page in take(&mut self.unplaced) {
            let words = self.outdated.get_mut(&page).into_iter().flatten();
            words
                .filter(|its| its.1 == u64::MAX)
                .for_each(|its| its.1 = end);
        }
    }

    /// Where to look for a page's units. `found_by`: see [`Store::salted`]. The table is left to the caller, as it takes a read.
    fn sources(&mut self, page: &Page, found_by: &Page) -> Sources {
        let mut waiting: Vec<(Image, bool)> = Vec::new();
        let (mut anew, mut regions, mut is_short) = (false, Vec::new(), false);
        let outdated = self.outdated.get(page).cloned().unwrap_or_default();
        let leaving = self.leaving.as_ref().map(|its| &*its.batch);
        for (batch, is_leaving) in leaving
            .map(|its| (its, true))
            .into_iter()
            .chain([(&self.batch, false)])
        {
            // Those that wait here were made later.
            let is_old = |unit: &Image| {
                is_leaving
                    && outdated
                        .iter()
                        .any(|&(word, before)| before == u64::MAX && unit.uses(word))
            };
            regions.extend(batch.regions(page).iter().cloned());
            if batch.is_anew(page) {
                anew = true;
                waiting.retain(|(_, optimized)| *optimized);
            }
            let [quick, optimized] = batch.units(page);
            // A page has thousands where many places are jumped to.
            if waiting
                .try_reserve_exact(quick.len() + optimized.len())
                .is_err()
            {
                is_short = true;
                continue;
            }
            let quick = quick.iter().map(|unit| (unit, false));
            let units = quick.chain(optimized.iter().map(|unit| (unit, true)));
            waiting.extend(
                units
                    .filter(|(unit, _)| !is_old(unit))
                    .map(|(unit, optimized)| (unit.clone(), optimized)),
            );
        }
        let known = self.known.profile(page);
        let profile = known.or_else(|| leaving?.profile(page)).cloned();
        let age = self.age;
        self.age = age.saturating_add(waiting.len() as u32);
        let newest = [&*self.merging, &self.newest];
        let lists = newest.iter().filter_map(|rows| rows.get(found_by));
        Sources {
            records: lists.flatten().copied().collect(),
            is_late: false,
            first: self.ring.first(),
            waiting,
            age,
            is_short,
            anew,
            profile,
            regions,
            outdated,
        }
    }

    /// Counts a unit that does not go to the file, by the reason.
    fn lose(&mut self, why: impl FnOnce(&mut Why) -> &mut u64) {
        self.tally.lost += 1;
        *why(&mut self.tally.why) += 1;
    }

    /// Remembers that a unit of this page is not on its way to the file.
    fn refuse(&mut self, page: &Page, was_late: bool) {
        if self.refused.len() < REFUSED || self.refused.contains_key(page) {
            let its = self.refused.entry(*page).or_default();
            its.count += 1;
            its.was_late |= was_late;
        }
    }

    /// Has these units of a page go to the file once more, but for those that are on their way there. `start`: the number of the start
    /// that used them last, if that is an earlier one.
    fn add_again(&mut self, page: &Page, places: &[Place], regions: &[Region], start: Option<u32>) {
        let start = start.filter(|_| !self.batch.has(page));
        let mut all: Vec<&Place> = Vec::new();
        if all.try_reserve_exact(places.len()).is_err() {
            return;
        }
        all.extend(places);
        // The newest last, as they were added.
        all.sort_unstable_by_key(|place| place.age);
        all.dedup_by_key(|place| place.age);
        for place in all {
            let waits = self.batch.units(page)[usize::from(place.optimized)]
                .iter()
                .any(|unit| unit.is(&place.unit));
            if waits {
                continue;
            }
            if place.optimized {
                self.batch.add_optimized(page.0, page.1, &place.unit);
            } else {
                self.batch.add(page.0, page.1, &place.unit);
            }
        }
        for region in regions {
            let mut waits = self.batch.regions(page).iter();
            if !waits.any(|other| regions::is_for(other, region)) {
                self.batch.add_region(page.0, page.1, region.clone());
            }
        }
        self.batch.used_by(page, start);
    }

    /// Has a unit of several pages at hand, under each of them. `is_new`: it takes the place of another one for its entry.
    fn list(&mut self, ctx: Ctx, region: &Region, is_new: bool, gone: &mut Vec<Half<Vec<Region>>>) {
        let bytes = share(region);
        for (at, (_, page)) in region.0.iter().enumerate() {
            if region.0[..at].iter().any(|(_, before)| before == page) {
                continue;
            }
            let page = (*page, ctx);
            if let Some(list) = self.regions.get(&page, gone) {
                let is_there = list.iter().any(|other| regions::is_for(other, region));
                if is_there && !is_new {
                    continue;
                }
                list.retain(|other| !regions::is_for(other, region));
                list.push(region.clone());
                self.regions.grow(bytes, gone);
            } else {
                self.regions.grow(bytes, gone);
                self.regions.of[0].insert(page, Vec::from([region.clone()]));
            }
        }
    }
}

impl<'a> Kept<'a> {
    /// As [`Kept::open_for`], for threads that have a CPU each.
    #[cfg(not(target_os = "none"))]
    #[must_use]
    pub fn open(file: &'a dyn Sink, identity: Identity, room: Room) -> Kept<'a> {
        Kept::open_for(Begins::Anew, file, identity, room, Waits::SPINNING)
    }

    /// Reads the file's indexes, for a run that begins like this. vCPUs wait for each other by `waits`.
    #[must_use]
    pub fn open_for(
        begins: Begins,
        file: &'a dyn Sink,
        identity: Identity,
        room: Room,
        waits: Waits,
    ) -> Kept<'a> {
        let identities = wanted(&identity);
        let (ring, is_known) = Ring::open(file);
        let mut had_another = false;
        if is_known {
            // It may be on no more than a disk. The filter is read here and now, and then each page that runs for the first time asks the
            // table. A large one is read where it is needed.
            let [filter, table] = ring.shape().used(ring.wide());
            let table = Some(table).filter(|table| table.len() <= TABLE);
            let pieces = once(filter).chain(table);
            let pieces = pieces.filter(|piece| !piece.is_empty());
            file.hand(pieces.map(Act::ReadAhead).collect());
        } else if file.size() > 0 && room.waiting != 0 {
            // Another form, or nothing: looked at before it goes.
            let mut first = [0; 8];
            had_another = file.read(0, &mut first) && first != [0; 8];
            file.hand(Vec::from([Act::GiveBack(0..file.size())]));
        }
        let rows = room.index / WAITS / 4;
        let most_rows = 3 * rows.max(MOST_RECORDS);
        let Opened {
            store,
            ring,
            filter,
            newest,
            unnoted,
            unlisted,
            found,
        } = Store::open(file, &identities, most_rows);
        let kept = Kept {
            file,
            store,
            table: Rows::new(ring.shape(), room.table, waits),
            blocks: ring.blocks(),
            identities,
            begins,
            found: if had_another {
                Found::AnotherForm
            } else {
                found
            },
            at_hand: room.at_hand,
            held: BATCH.max(room.waiting / 2),
            since: ring.end(),
            start: ring.start(),
            next_rest: AtomicU64::new(0),
            wide: AtomicU64::new(ring.wide()),
            wanted: Wanted::new(file.size(), ring.shape().blocks()),
            rested: AtomicBool::new(false),
            hurries: AtomicBool::new(false),
            rows,
            most_rows,
            new: Lock::new(
                New {
                    batch: Batch::default(),
                    known: Batch::default(),
                    newest: BTreeMap::new(),
                    rows: 0,
                    unnoted,
                    unlisted,
                    merging: Arc::default(),
                    leaves: 0,
                    merge: None,
                    merges: false,
                    stuck: false,
                    turn: false,
                    filter,
                    ring,
                    outdated: BTreeMap::new(),
                    unplaced: BTreeSet::new(),
                    age: NEW,
                    old: [0; 2],
                    mark: (0, [0; 2]),
                    busy: false,
                    leaving: None,
                    oldest: None,
                    freed: false,
                    has_old: false,
                    refused: BTreeMap::new(),
                    unsure: BTreeSet::new(),
                    again: [const { BTreeSet::new() }; 2],
                    at_hand: Halves::new(Bound::AtHand, room.at_hand),
                    profiles: Halves::new(Bound::Profiles, room.profiles),
                    regions: Halves::new(Bound::Regions, room.regions),
                    entries: Halves::new(Bound::Entries, room.entries),
                    partly: BTreeSet::new(),
                    most_waiting: room.waiting,
                    owed: 0,
                    tally: Tally {
                        again: (room.waiting != 0).then_some(0),
                        ..Tally::default()
                    },
                },
                waits,
            ),
            going: Going::new(waits),
            forgotten: Going::new(waits),
            unknown: Going::new(waits),
            parted: Going::new(waits),
            left: Going::new(waits),
        };
        kept.new.lock().note(&newest, usize::MAX);
        if is_known {
            kept.read_ahead();
        }
        kept
    }

    /// Does `run` with the lock held that all of these take, for a test of how others wait for it.
    #[cfg(feature = "checks")]
    pub fn with_lock<T>(&self, run: impl FnOnce() -> T) -> T {
        let _new = self.new.lock();
        run()
    }

    /// Has the host read ahead what the last run that began like this one wanted of the file at first, and what came to it since. A machine
    /// that goes on has it read what the last start wanted as well, behind that: nobody may have used the one before for its first minute.
    /// Never the newest batches where they are another translator's, or may be: all units there would be read for nothing.
    fn read_ahead(&self) {
        let (first, end, had_another) = {
            let ring = &self.new.lock().ring;
            (ring.first(), self.since, ring.old().is_some())
        };
        let mut newest = end.saturating_sub((AHEAD / ALIGN) as u64);
        let mut ranges = Vec::new();
        let start = Some(Begins::Anew).filter(|&start| self.begins != start);
        for begins in once(self.begins).chain(start) {
            let told = self.wanted_by(begins);
            ranges.extend(told.ranges);
            newest = newest.max(told.place);
        }
        let is_others = matches!(self.found, Found::Others(_)) || had_another && ranges.is_empty();
        if ranges.is_empty() {
            // Nobody knows which blocks of the table: without its rows none of the units is of use.
            let [_, table] = self.table.shape().used(self.wide.load(Ordering::Relaxed));
            ranges.push(table);
        }
        if !is_others {
            ranges.extend(self.blocks.pieces(newest.clamp(first, end)..end));
        }
        ranges.retain(|range| !range.is_empty());
        for some in ranges.chunks(AT_ONCE) {
            while !self.file.ready() {
                spin_loop();
            }
            self.file
                .hand(some.iter().cloned().map(Act::ReadAhead).collect());
        }
    }

    /// What the last run that began like this has noted. Nothing if none has.
    fn wanted_by(&self, begins: Begins) -> Told {
        let note = loop {
            match self.read_profile(&self.sources(&self.note(begins), KNOWN)) {
                Ok(note) => break note,
                Err(Late::Short) => break None,
                Err(Late::Away) => spin_loop(),
            }
        };
        let (wide, shape) = (self.wide.load(Ordering::Relaxed), self.table.shape());
        let read =
            |note: Profile| last::read(&note, self.file.size(), wide, |slot| shape.at(slot)).ok();
        let note = note.and_then(read);
        note.unwrap_or_default()
    }

    /// The page that is for the note of what runs that begin like this want of the file.
    fn note(&self, begins: Begins) -> Page {
        (last::page(&self.identities[UNITS], begins), Ctx(0))
    }

    /// Notes for the next run that begins like this one what it has wanted.
    fn note_wanted(&self) {
        let (page, ctx) = self.note(self.begins);
        if let Some(note) = self
            .wanted
            .note(self.since, self.wide.load(Ordering::Relaxed))
        {
            self.profiled(page, ctx, &note);
        }
    }

    /// What was in the file at the start.
    #[must_use]
    pub const fn found(&self) -> Found {
        self.found
    }

    /// What came of it so far.
    #[must_use]
    pub fn tally(&self) -> Tally {
        let new = self.new.lock();
        Tally {
            at_hand: (new.at_hand.bytes + new.at_hand.before) as u64,
            table: self.table.counts(),
            ..new.tally
        }
    }

    /// A unit with an entry at `word` of this page, made from these very words of it, in this run or in
    /// an earlier one: the one that was made with more care, if there is one.
    pub fn unit(&self, page: PageDigest, ctx: Ctx, word: u32, words: &[u32]) -> Option<Image> {
        self.find(page, ctx, word, words, None)
    }

    /// The same, but if there is none, it adds to `to` what [`Kept::known`] does. Whoever makes one asks for that next, and all vCPUs
    /// want the lock.
    pub fn unit_or_known(
        &self,
        page: PageDigest,
        ctx: Ctx,
        word: u32,
        words: &[u32],
        to: &mut Words,
    ) -> Option<Image> {
        self.find(page, ctx, word, words, Some(to))
    }

    fn find(
        &self,
        page: PageDigest,
        ctx: Ctx,
        word: u32,
        words: &[u32],
        mut to: Option<&mut Words>,
    ) -> Option<Image> {
        let (key, short) = ((page, ctx), u16::try_from(word).ok()?);
        let (mut gone, mut left) = (self.going.gone(), self.left.gone());
        let since = regret::now();
        let mut new = self.new.lock();
        if let Some(its) = new.entries.get(&key, &mut left.lists)
            && !its.has(short)
        {
            if let Some(to) = to {
                its.tell(to);
            }
            return None;
        }
        let at_word = |new: &mut New, gone: &mut Vec<_>, _| {
            let its = new.page(&key, gone)?;
            let found = its.at(short);
            // Else the rest is to be read first.
            let is_told = found[0].is_none() && its.unread.is_empty() && !its.is_old;
            if let Some(to) = to.take_if(|_| is_told) {
                new.tell(&key, to, gone, &mut left.lists);
                regret::needed(Bound::Entries, named(&key, (0, 0))).took(since);
            }
            Some(found)
        };
        let (found, _) = self.read_with(new, key, bit(word), &mut gone.lists, at_word);
        let mut old = None;
        let mut places = found.unwrap_or_default().into_iter().flatten();
        let place = places.find(|place| {
            let is_right = place.unit.is_of(words);
            if place.optimized && !is_right {
                old = Some(place.unit.clone());
            }
            is_right
        });
        if let Some(old) = old
            && let Some(its) = self.new.lock().page(&key, &mut gone.lists)
        {
            // It costs a comparison each time, and has more words than others that may have changed.
            its.places.retain(|place| !place.unit.is(&old));
        }
        let Some(place) = place else {
            if let Some(to) = to {
                self.known(page, ctx, to);
            }
            return None;
        };
        let mut new = self.new.lock();
        new.tally.found += 1;
        new.owed = new.owed.saturating_sub(worth(&place.unit));
        Some(place.unit)
    }

    /// What earlier runs of a page have shown, in this start or before it.
    pub fn profile(&self, page: PageDigest, ctx: Ctx) -> Option<Profile> {
        let (key, mut gone) = ((page, ctx), self.unknown.gone());
        let known = |new: &mut New, gone: &mut Vec<_>| new.profiles.get(&key, gone).cloned();
        if let Some(known) = known(&mut self.new.lock(), &mut gone.lists) {
            return known;
        }
        self.store.use_page(key.0);
        let from = self.sources(&key, KNOWN);
        let profile = self.read_profile(&from);
        let mut new = self.new.lock();
        let Ok(profile) = profile else {
            if new.unsure.len() < REFUSED {
                new.unsure.insert(key);
            }
            return None;
        };
        new.unsure.remove(&key);
        // Another vCPU may have been quicker.
        known(&mut new, &mut gone.lists).unwrap_or_else(|| {
            new.know(&key, profile.clone(), &mut gone.lists);
            profile
        })
    }

    /// Keeps what is known of a page now, in place of what was: it is for whoever writes it to put both together. It leaves for the
    /// file as units do.
    pub fn profiled(&self, page: PageDigest, ctx: Ctx, profile: &Profile) {
        let (key, mut gone) = ((page, ctx), self.unknown.gone());
        if !self.has_room() {
            return;
        }
        let mut new = self.new.lock();
        new.know(&key, Some(profile.clone()), &mut gone.lists);
        // They are small, and few pages have one that changes much.
        if new.unsure.contains(&key) || new.most_waiting == 0 {
            return;
        }
        if new.known.size() < new.most_waiting / 4 {
            new.known.add_profile(page, ctx, profile.clone());
        } else {
            new.tally.unnoted += 1;
        }
    }

    fn read_profile(&self, from: &Sources) -> Result<Option<Profile>, Late> {
        if from.profile.is_some() {
            return Ok(from.profile.clone());
        }
        // The table's are older than the others.
        let Some(last) = from.records.last() else {
            return if from.is_late {
                Err(Late::Away)
            } else {
                Ok(None)
            };
        };
        let mut bytes = self.read_records([last], from.first);
        let bytes = bytes.pop().unwrap_or(Ok(None))?;
        Ok(bytes.map(|bytes| Profile::of_a_run(&bytes)))
    }

    /// As the table is now. While it is read another vCPU may give it more blocks, and the rows that belong to those leave the one that
    /// is read here.
    fn sources(&self, key: &Page, which: usize) -> Sources {
        loop {
            let (from, wide) = self.sources_once(key, which);
            // The rows were read before this.
            fence(Ordering::Acquire);
            if self.wide.load(Ordering::Relaxed) == wide {
                return from;
            }
        }
    }

    /// Where to look, and how many blocks the table had in use then.
    fn sources_once(&self, key: &Page, which: usize) -> (Sources, u64) {
        let page = self.store.salted(*key)[which];
        let mut new = self.new.lock();
        let settled = new.settle(self.file, self.most_rows);
        let mut from = new.sources(key, &page);
        let wide = new.ring.wide();
        let may_have = new.filter.may_have(page.0, wide);
        drop(new);
        drop(settled);
        if may_have {
            // Behind the look at the newest: they are there until the table has them.
            let list = &mut from.records;
            let blocks = self.table.read_with(table::slot(page.0, wide), wide);
            blocks.for_each(|slot| self.wanted.add_block(slot));
            match self.table.of(self.file, wide, &page, from.first) {
                Ok(rows) => list.extend(rows),
                Err(_) => from.is_late = true,
            }
            // While they are on their way they are in both.
            list.sort_unstable_by_key(Record::order);
            list.dedup_by_key(|record| record.order());
        }
        (from, wide)
    }

    /// The bytes of each of these records, all with one call of the host. `None` for one whose batch has left, or that is damaged.
    fn read_records<'r>(
        &self,
        records: impl IntoIterator<Item = &'r Record>,
        first: u64,
    ) -> Vec<Given> {
        let mut are_there = Vec::new();
        let mut its = Vec::new();
        for record in records {
            let place = u64::from(record.batch);
            are_there.push(place >= first);
            if place >= first {
                let (at, range) = (self.blocks.at(place), record.range());
                self.wanted.add(at + range.start..at + range.end);
                its.push((at, record));
            }
        }
        let mut read = self.store.read(self.file, &its).into_iter();
        let its = |is_there: bool| is_there.then(|| read.next()).flatten().unwrap_or(Ok(None));
        are_there.into_iter().map(its).collect()
    }

    /// Adds to `to` the words of a page that units of it can be entered at, of this run or an earlier one.
    pub fn known(&self, page: PageDigest, ctx: Ctx, to: &mut Words) {
        let (key, mut gone, mut left) = ((page, ctx), self.going.gone(), self.left.gone());
        let since = regret::now();
        let mut new = self.new.lock();
        if let Some(its) = new.entries.get(&key, &mut left.lists) {
            its.tell(to);
            return;
        }
        self.read_with(new, key, ALL, &mut gone.lists, |new, gone, _| {
            new.tell(&key, to, gone, &mut left.lists);
        });
        regret::needed(Bound::Entries, named(&key, (0, 0))).took(since);
    }

    /// The units of a page that this run has made, but `one`, and but for those that have a newer one at each of their entries. The
    /// newest come first. Those of the file aren't among them: there, what was made at about the same time is one unit already, and
    /// another of the page is often for a program that nobody starts today.
    pub fn all(&self, page: PageDigest, ctx: Ctx, one: Option<&Image>) -> All {
        let key = (page, ctx);
        let mut gone = self.going.gone();
        let mut firsts: Vec<Place> = Vec::new();
        self.read(key, 0, &mut gone.lists, |new, gone, _| {
            let places = new.page(&key, gone).map_or(&[][..], |its| &its.places);
            // Mostly the file has them all.
            let is_some = places.iter().any(|place| place.age >= NEW);
            let places = if is_some { places } else { &[] };
            let words = places.chunk_by(|a, b| a.made.0 == b.made.0);
            if firsts.try_reserve_exact(words.clone().count()).is_ok() {
                let first = words.filter_map(|word| word.first());
                firsts.extend(first.filter(|place| place.age >= NEW).cloned());
            }
        });
        firsts.sort_unstable_by_key(|place| Reverse(place.age));
        firsts.dedup_by_key(|place| place.age);
        let mut units: Vec<Image> = firsts.into_iter().map(|place| place.unit).collect();
        units.retain(|unit| one.is_none_or(|one| !unit.is(one)));
        All(units.into_iter())
    }

    /// Whether there is memory for what is allocated for a moment. If not, the units at hand go first, which can be
    /// had again: ask before something is made, as it can't be refused then.
    #[must_use]
    pub fn has_room(&self) -> bool {
        self.file.room() || {
            let (mut gone, mut parted) = (self.going.gone(), self.parted.gone());
            let mut left = self.left.gone();
            {
                let mut new = self.new.lock();
                new.at_hand.clear(&mut gone.lists);
                new.entries.clear(&mut left.lists);
                new.regions.clear(&mut parted.lists);
            }
            drop((gone, parted, left));
            self.going.free_all();
            self.left.free_all();
            self.unknown.free_all();
            self.parted.free_all();
            self.forgotten.free_all();
            self.file.room()
        }
    }

    /// Has the units of a page at hand that may be entered at one of these [words](bit), if there is memory for them, and does `then`
    /// under the same lock, or the page might have to go before. And why the file may have more of them, which come later: from a disk, or
    /// once it is [worth reading](New::owed) again, or there was no memory. `then` is told that too.
    fn read<T>(
        &self,
        key: Page,
        words: u64,
        gone: &mut Vec<Half<OfPage>>,
        then: impl FnOnce(&mut New, &mut Vec<Half<OfPage>>, Option<Late>) -> T,
    ) -> (T, Option<Late>) {
        self.read_with(self.new.lock(), key, words, gone, then)
    }

    /// The same for one that has the lock.
    fn read_with<T>(
        &self,
        mut new: Guard<'_, New>,
        key: Page,
        words: u64,
        gone: &mut Vec<Half<OfPage>>,
        then: impl FnOnce(&mut New, &mut Vec<Half<OfPage>>, Option<Late>) -> T,
    ) -> (T, Option<Late>) {
        let since = regret::now();
        let now = self.file.now();
        let wanted = {
            let its = new.page(&key, gone);
            let mut is_away = its
                .as_ref()
                .is_some_and(|its| its.is_old && its.is_away(None, now));
            let wanted = its.filter(|its| !its.is_old).map(|its| {
                let mut wanted = its.wanted(words);
                let all = wanted.len();
                wanted.retain(|(_, record)| !its.is_away(Some(record), now));
                is_away = wanted.len() < all;
                wanted
            });
            if is_away && wanted.as_ref().is_none_or(Vec::is_empty) {
                new.tally.spared += 1;
                let late = Some(Late::Away);
                return (then(&mut new, gone, late), late);
            }
            if wanted.as_ref().is_some_and(Vec::is_empty) {
                return (then(&mut new, gone, None), None);
            }
            if new.owed > self.at_hand {
                new.tally.unread += 1;
                // What is made meanwhile is at hand, and the page is looked for in the file another time.
                if new.page(&key, gone).is_none() {
                    let its = OfPage {
                        is_old: true,
                        ..OfPage::default()
                    };
                    new.at_hand.of[0].insert(key, its);
                }
                let late = Some(Late::Away);
                return (then(&mut new, gone, late), late);
            }
            let wanted = wanted.map(|wanted| (wanted, is_away, new.ring.first()));
            drop(new);
            wanted
        };
        if let Some((wanted, is_away, first)) = wanted {
            let (read, late) = self.read_units(&wanted, first);
            let is_late = late == Some(Late::Away);
            let late = late.max(is_away.then_some(Late::Away));
            // Else its batch has left the file, and what was used of it went there once more.
            let is_there = read.iter().all(|read| !read.units.is_empty());
            let mut new = self.new.lock();
            new.owed += bytes_of(&read);
            if is_there && new.put(&key, &read, gone, since) {
                new.tally.pages += 1;
                if let Some(its) = new.page(&key, gone) {
                    its.looked(&wanted, is_late, self.file.now());
                }
                return (then(&mut new, gone, late), late);
            }
            if !is_there && let Some(its) = new.page(&key, gone) {
                its.unread.clear();
                its.is_old = true;
            }
        }
        let mut parted = self.parted.gone();
        self.store.use_page(key.0);
        let from = self.sources(&key, UNITS);
        let (mut its, is_all) = self.page(&from);
        let wanted = its.wanted(words);
        let (read, late) = self.read_units(&wanted, from.first);
        let (regions, are_late) = self.read_regions(&from);
        its.is_old |= from.is_late || are_late.is_some();
        let is_unknown = from.is_late || are_late == Some(Late::Away);
        let mut new = self.new.lock();
        new.owed += bytes_of(&read);
        // Another vCPU may have done the same, and added to it.
        let there = new.page(&key, gone);
        if there.as_ref().is_none_or(|there| there.is_old) {
            // A page that is late is looked for again and again. Counted anew each time it would have all others go.
            let had = there.as_ref().and_then(|there| there.size()).unwrap_or(0);
            if let Some(there) = there {
                its.away = take(&mut there.away);
                // Those that this run made may be nowhere else, and what the file has now may be late.
                there.places.retain(|place| place.age >= NEW || its.is_old);
                if its.places.try_reserve(there.places.len()).is_ok() {
                    its.places.append(&mut there.places);
                    settle(&mut its.places);
                }
            }
            if !is_all {
                new.partly.insert(key);
            }
            new.tally.pages += u64::from(!read.is_empty());
            let size = its.size().unwrap_or(0);
            new.at_hand.grow(size.saturating_sub(had), gone);
            new.at_hand.of[0].insert(key, its);
        }
        new.put(&key, &read, gone, since);
        if let Some(its) = new.page(&key, gone) {
            let now = self.file.now();
            its.looked(&wanted, late == Some(Late::Away), now);
            if is_unknown {
                its.late(None, now);
            } else {
                its.away.retain(|(what, _)| what.is_some());
            }
        }
        for region in &regions {
            new.list(key.1, region, false, &mut parted.lists);
        }
        let late = late.max(from.is_late.then_some(Late::Away));
        (then(&mut new, gone, late), late)
    }

    /// The units of these records of a page, but for those that are late, and why if there are such.
    fn read_units(&self, wanted: &[(u32, Record)], first: u64) -> (Vec<Read>, Option<Late>) {
        let mut late = None;
        let read = self.read_records(wanted.iter().map(|(_, record)| record), first);
        let units = |(&(age, record), bytes): (&(u32, Record), Given)| {
            let bytes = match bytes {
                Ok(bytes) => bytes,
                Err(why) => {
                    late = late.max(Some(why));
                    return None;
                }
            };
            // More would be all that is at hand.
            let bytes = bytes.filter(|bytes| block(bytes.as_slice()) <= self.at_hand / 2);
            let bytes = bytes.map(Arc::new);
            let mut units = Vec::new();
            for its in bytes
                .iter()
                .flat_map(|bytes| Image::all_of(bytes, 0))
                .zip(age..age + OF_RECORD)
            {
                if units.try_reserve(1).is_err() {
                    units.clear();
                    break;
                }
                units.push(its);
            }
            Some(Read { record, units })
        };
        (wanted.iter().zip(read).filter_map(units).collect(), late)
    }

    /// The units of several pages that are entered in a page, one for an entry, in the same way.
    fn read_regions(&self, from: &Sources) -> (Vec<Region>, Option<Late>) {
        let mut late = None;
        let records = from.records.iter().rev();
        let records = records.filter(|record| record.kind() == Some(Kind::Region));
        let records = self.read_records(records, from.first);
        let read = |bytes: Given| match bytes {
            Ok(bytes) => regions::read(&Arc::new(bytes?)),
            Err(why) => {
                late = late.max(Some(why));
                None
            }
        };
        let mut found: Vec<Region> = Vec::new();
        for region in
            (from.regions.iter().rev().cloned()).chain(records.into_iter().filter_map(read))
        {
            if !found.iter().any(|newer| regions::is_for(newer, &region)) {
                found.push(region);
            }
        }
        (found, late)
    }

    /// What there is of a page: the units that are on their way to the file, and the records that are there. And whether those aren't
    /// more than may be at hand.
    fn page(&self, from: &Sources) -> (OfPage, bool) {
        let waiting = from.waiting.iter().zip(from.age..);
        let waiting = waiting.map(|((unit, optimized), age)| places_of(unit, age, *optimized));
        // Of the newest batches the rows of those that have left may still be noted.
        let is_unit = |record: &&Record| {
            let is_other = matches!(record.kind(), None | Some(Kind::Profile | Kind::Region));
            u64::from(record.batch) >= from.first && !is_other
        };
        let records: Vec<&Record> = from.records.iter().filter(is_unit).collect();
        let is_anew = |record: &&Record| record.kind() == Some(Kind::Anew);
        let anew = if from.anew {
            records.len()
        } else {
            records.iter().rposition(is_anew).unwrap_or(0)
        };
        // No page has more, but their ages are to be less than those of this run.
        let first = records.len().saturating_sub((NEW / OF_RECORD) as usize);
        let counts =
            |at: usize, record: &Record| at >= anew || record.kind() == Some(Kind::Optimized);
        let unread = records.iter().enumerate().skip(first);
        let unread = unread.filter(|(at, record)| counts(*at, record));
        let unread = unread.map(|(at, record)| ((at - first) as u32 * OF_RECORD, **record));
        let unread: Vec<(u32, Record)> = unread.collect();
        let bytes: usize = unread.iter().map(|(_, record)| record.range().len()).sum();
        let is_all = bytes <= self.at_hand / 4;
        let mut places: Vec<Place> = Vec::new();
        let many = waiting.clone().map(|places| places.len()).sum();
        let has_room = places.try_reserve_exact(many).is_ok();
        if has_room {
            places.extend(waiting.flatten());
            settle(&mut places);
        }
        // Without all of them the page is looked for anew next time.
        let is_old = from.is_short || !has_room;
        (
            OfPage {
                places,
                unread,
                is_old,
                lacks: false,
                away: Vec::new(),
            },
            is_all,
        )
    }

    /// Keeps a unit that was asked for at `word` of a page: at hand, and for the file if that has none
    /// for it yet. Says whether it was at hand before and had to go.
    pub fn add(&self, page: PageDigest, ctx: Ctx, word: u32, unit: &Image) -> Again {
        let since = regret::now();
        let Ok(word) = u16::try_from(word) else {
            return Again::NONE;
        };
        // The asked for one first: where there are too many, it is the one that counts.
        let places = places_of(unit, 0, false);
        let first = (word, places.clone().next().map_or(0, |place| place.made.1));
        let mut entries = Vec::with_capacity(places.len());
        entries.push(first);
        entries.extend(places.map(|place| place.made).filter(|made| *made != first));
        let room = self.has_room();
        let key = (page, ctx);
        let was_at_hand = regret::needed(Bound::AtHand, named(&key, first));
        if !room {
            let mut new = self.new.lock();
            new.tally.made += 1;
            new.owed = new.owed.saturating_sub(worth(unit));
            new.lose(|why| &mut why.memory);
            return was_at_hand;
        }
        let (mut gone, mut left) = (self.going.gone(), self.left.gone());
        let mut new = self.new.lock();
        // Whether nobody has one for the word yet, as is known then without a look at the file.
        let its = new.entries.get(&key, &mut left.lists);
        let is_first = its.is_some_and(|its| !its.has(word));
        let words = if is_first { 0 } else { bit(word.into()) };
        // Whether enough waits for the file.
        let note = |new: &mut New, gone: &mut Vec<_>, late: Option<Late>| {
            new.tally.made += 1;
            new.owed = new.owed.saturating_sub(worth(unit));
            let is_late = late.is_some() && !is_first;
            new.entered(&key, entries.iter().map(|made| made.0), &mut left.lists);
            let (mut known, mut enough) = (false, false);
            let age = new.age;
            new.age = age.saturating_add(1);
            if let Some(OfPage { places, .. }) = new.page(&key, gone) {
                let its = places.iter().filter(|place| place.made.0 == word);
                let its = its.filter(|place| !place.optimized);
                (known, enough) = (
                    its.clone().any(|place| place.made == first),
                    its.count() >= FOR_A_WORD,
                );
                for &made in &entries {
                    let unit = unit.clone();
                    let place = Place {
                        made,
                        age,
                        optimized: false,
                        unit,
                    };
                    put_first(places, place);
                }
                let places = entries.len() * size_of::<Place>();
                new.at_hand.grow(block(unit.bytes()) + 2 * places, gone);
            }
            if new.most_waiting == 0 {
                return false;
            }
            if known {
                new.tally.again = new.tally.again.map(|times| times + 1);
                return false;
            }
            // Counted by the page, as it isn't known which units it had.
            regret::needed(Bound::Added, named(&self.store.salted(key)[UNITS], (0, 0))).took(since);
            let is_partly = new.partly.contains(&key);
            let is_wanted = !enough && !is_partly;
            // While it isn't known whether the file has the same, it waits.
            let has_room = new.batch.size() < new.most_waiting && !is_late;
            if is_wanted && !has_room {
                new.refuse(&key, is_late);
            }
            let kept = is_wanted && has_room && new.batch.add(page, ctx, unit);
            if !kept {
                new.lose(|why| {
                    if enough {
                        &mut why.enough
                    } else if is_partly {
                        &mut why.partly
                    } else if is_late {
                        &mut why.late
                    } else if !has_room {
                        &mut why.full
                    } else {
                        &mut why.memory
                    }
                });
            }
            if new.batch.size() >= self.held / 2 {
                // It is for one that rests, if there is one.
                self.next_rest.store(0, Ordering::Relaxed);
            }
            !new.busy && new.batch.size() >= self.held
        };
        if self.read_with(new, key, words, &mut gone.lists, note).0 {
            self.hand_over(UNITS, self.held, u64::MAX, PIECE, Who::Works);
        }
        was_at_hand
    }

    /// Keeps a unit that was made with more care for the entries it has: at hand, and for the file. From now on it is the one that
    /// [`Kept::unit`] finds, until one of the words changes that it was made from.
    pub fn add_optimized(&self, page: PageDigest, ctx: Ctx, unit: &Image) {
        let key = (page, ctx);
        let mut gone = self.going.gone();
        if !self.has_room() {
            self.no_memory();
            return;
        }
        self.read(key, 0, &mut gone.lists, |_, _, _| ());
        let mut left = self.left.gone();
        {
            let mut new = self.new.lock();
            let new = &mut *new;
            let age = new.age;
            new.age = age.saturating_add(1);
            let words = places_of(unit, age, true).map(|place| place.made.0);
            new.entered(&key, words, &mut left.lists);
            if let Some(OfPage { places, .. }) = new.page(&key, &mut gone.lists) {
                let its = places_of(unit, age, true);
                let bytes = block(unit.bytes()) + 2 * its.len() * size_of::<Place>();
                its.for_each(|place| put_first(places, place));
                new.at_hand.grow(bytes, &mut gone.lists);
            }
            // More than others have: it took longer to make, and is worth more.
            let has_room = new.batch.size() < new.most_waiting / 2 * 3;
            let is_partly = new.partly.contains(&key);
            if is_partly || !has_room || !new.batch.add_optimized(page, ctx, unit) {
                if new.most_waiting != 0 {
                    new.lose(|why| {
                        if is_partly {
                            &mut why.partly
                        } else if !has_room {
                            &mut why.full
                        } else {
                            &mut why.memory
                        }
                    });
                }
                return;
            }
            if new.busy || new.batch.size() < self.held {
                return;
            }
        }
        self.hand_over(UNITS, self.held, u64::MAX, PIECE, Who::Works);
    }

    /// A unit that would go to the file, if there is one, does not, as there is no memory for it.
    fn no_memory(&self) {
        let mut new = self.new.lock();
        if new.most_waiting != 0 {
            new.lose(|why| &mut why.memory);
        }
    }

    /// The quick units of a page, of this run and of those before. None, and it says so, if not all can be had now.
    pub fn units(&self, page: PageDigest, ctx: Ctx) -> Units {
        let key = (page, ctx);
        let mut gone = self.going.gone();
        let its = |new: &mut New, gone: &mut Vec<Half<OfPage>>, _| {
            let (end, is_partly) = (new.age, new.partly.contains(&key));
            let its = new.page(&key, gone).filter(|_| !is_partly);
            // Without room some may not be at hand, and others may be late.
            let its = its.filter(|its| !its.is_old && its.wanted(ALL).is_empty());
            let mut places: Vec<Place> = Vec::new();
            let its = its.filter(|its| places.try_reserve_exact(its.places.len()).is_ok());
            let are_all = its.is_some();
            if let Some(its) = its {
                let its = its.places.iter().filter(|place| !place.optimized);
                places.extend(its.cloned());
            }
            (places, are_all, end)
        };
        let (mut places, are_all, end) = if self.has_room() {
            self.read(key, ALL, &mut gone.lists, its).0
        } else {
            its(&mut self.new.lock(), &mut gone.lists, None)
        };
        places.sort_unstable_by_key(|place| Reverse(place.age));
        places.dedup_by_key(|place| place.age);
        let list = places.into_iter().map(|place| place.unit).collect();
        Units { list, are_all, end }
    }

    /// Has these be the quick units of a page from now on, at hand and in the file, in place of all that there were, which `before` says.
    /// The first counts where two have an entry from the same words. What another vCPU made since `before` stays if none of these has its
    /// entry, and so do what was made with more care and what is known of the page. False: there is no room for them now, and
    /// nothing has changed.
    pub fn renew(&self, page: PageDigest, ctx: Ctx, before: &Units, units: &[Image]) -> bool {
        let key = (page, ctx);
        let mut gone = self.going.gone();
        let mut is_late = || {
            self.read(key, ALL, &mut gone.lists, |_, _, _| ())
                .1
                .is_some()
        };
        if !self.has_room() || is_late() {
            return false;
        }
        let mut entries: Vec<Made> = Vec::new();
        for unit in units {
            entries.extend(places_of(unit, 0, false).map(|place| place.made));
        }
        entries.sort_unstable();
        let mut left = self.left.gone();
        let old = {
            let mut new = self.new.lock();
            let new = &mut *new;
            let has_file = new.most_waiting != 0;
            if new.partly.contains(&key) || has_file && new.batch.size() >= new.most_waiting {
                return false;
            }
            let mut age = new.age;
            let Some(OfPage { places, unread, .. }) = new.page(&key, &mut gone.lists) else {
                return false;
            };
            // If the page had to go meanwhile.
            unread.retain(|(_, record)| record.kind() == Some(Kind::Optimized));
            let is_later = |place: &Place| {
                place.age >= before.end && entries.binary_search(&place.made).is_err()
            };
            let (stay, old): (Vec<Place>, Vec<Place>) = take(places)
                .into_iter()
                .partition(|place| place.optimized || is_later(place));
            // One of them may have several entries.
            let mut later: Vec<&Place> = stay.iter().filter(|place| !place.optimized).collect();
            later.sort_unstable_by_key(|place| place.age);
            later.dedup_by_key(|place| place.age);
            // The newest last, as if they had been added one by one.
            let all: Vec<Image> = (units.iter().rev().cloned())
                .chain(later.into_iter().map(|place| place.unit.clone()))
                .collect();
            *places = stay;
            let mut bytes = 0;
            for unit in units.iter().rev() {
                let its = places_of(unit, age, false);
                bytes += block(unit.bytes()) + 2 * its.len() * size_of::<Place>();
                its.for_each(|place| put_first(places, place));
                age = age.saturating_add(1);
            }
            new.age = age;
            new.at_hand.grow(bytes, &mut gone.lists);
            // Fewer words may have entries now, and units would end for nothing at the others.
            new.entries.remove(&key, &mut left.lists);
            if has_file {
                new.batch.renew(page, ctx, all);
                new.refused.remove(&key);
            }
            old
        };
        drop(old);
        if !self.new.lock().busy {
            self.hand_over(UNITS, self.held, u64::MAX, PIECE, Who::Works);
        }
        true
    }

    /// Keeps a unit made from several pages, in place of an earlier one for the same entry: at hand, and for the file as long as those
    /// that were [made with more care](Kept::add_optimized). `pages` says how many bytes each is from the first one, where the unit is
    /// entered, and what is in it. None is kept if there are more than [`REGION_PAGES`]. No other call gives such a unit out, and
    /// [`Kept::outdate`] doesn't touch it.
    pub fn add_region(&self, ctx: Ctx, pages: &[(i64, PageDigest)], unit: &Image) {
        let mut parted = self.parted.gone();
        let region = (pages.into(), unit.clone());
        let Some((_, page)) = pages.first() else {
            return;
        };
        if pages.len() > REGION_PAGES || regions::entry(&region).is_none() {
            return;
        }
        if !self.has_room() {
            self.no_memory();
            return;
        }
        {
            let mut new = self.new.lock();
            new.list(ctx, &region, true, &mut parted.lists);
            if new.most_waiting == 0 {
                return;
            }
            if new.batch.size() >= new.most_waiting / 2 * 3 {
                new.lose(|why| &mut why.full);
                return;
            }
            new.batch.add_region(*page, ctx, region);
            if new.busy || new.batch.size() < self.held {
                return;
            }
        }
        self.hand_over(UNITS, self.held, u64::MAX, PIECE, Who::Works);
    }

    /// The units of several pages of which this is one: those that are entered in it, and of the others those whose first page was asked
    /// for in this run. So whoever asks for each page as it comes finds each unit by the last one of its pages. It reads the file only
    /// if the page's own units aren't at hand either.
    pub fn regions(&self, page: PageDigest, ctx: Ctx) -> Vec<Region> {
        let key = (page, ctx);
        let (mut gone, mut parted) = (self.going.gone(), self.parted.gone());
        self.read(key, 0, &mut gone.lists, |new, _, _| {
            let list = new.regions.get(&key, &mut parted.lists);
            list.map_or(Vec::new(), |list| list.clone())
        })
        .0
    }

    /// Forgets the units made from this word of a page, among others: others are to be made, which the file
    /// gets too. The next start then takes these.
    pub fn outdate(&self, page: PageDigest, ctx: Ctx, word: u32) {
        let key = (page, ctx);
        let mut gone = self.going.gone();
        self.read(key, 0, &mut gone.lists, |_, _, _| ());
        let mut left = self.left.gone();
        let mut new = self.new.lock();
        new.entries.remove(&key, &mut left.lists);
        let New {
            at_hand,
            batch,
            leaving,
            outdated,
            unplaced,
            ring,
            ..
        } = &mut *new;
        let Some(OfPage { places, .. }) = at_hand.of[0].get_mut(&key) else {
            return;
        };
        let old = |place: &mut Place| place.unit.uses(word);
        let old: Vec<Place> = places.extract_if(.., old).collect();
        // Those in the file, or on their way there, would come back once the page had to go.
        batch.outdate(&key, word);
        if outdated.len() >= OUTDATED {
            // They may come back, and are found to be old again.
            outdated.clear();
            unplaced.clear();
        }
        let before = if leaving.is_some() {
            unplaced.insert(key);
            u64::MAX
        } else {
            ring.end()
        };
        let words = outdated.entry(key).or_default();
        words.retain(|its| its.0 != word);
        words.push((word, before));
        drop(new);
        drop(old);
    }

    /// This run, of a machine of that size, comes to `end` where room is short, as far as anybody knows by now: for the next one, by the file's
    /// [`Ends`](super::Ends).
    pub fn ended(&self, size: u64, end: u16) {
        self.new.lock().ring.ended(size, end);
    }

    /// Hands over what is there, as a machine that ends does. False: the batch before is not written
    /// yet, so ask again.
    pub fn save(&self) -> bool {
        while self.offer() {}
        for which in [UNITS, KNOWN] {
            while self.hand_over(which, 0, u64::MAX, BATCH, Who::Rests) {}
        }
        let new = self.new.lock();
        let is_empty = new.batch.is_empty() && new.known.is_empty();
        let is_over = is_empty && !new.busy && new.refused.is_empty();
        drop(new);
        is_over && self.end()
    }

    /// From now on [`Kept::save`] goes on without what the file is late with. For the end of a machine, after some patience: a disk may take
    /// seconds for one read, and nobody is there any more to wait for it, so all units of this run would be lost for a few old ones.
    ///
    /// Then units go to the file though it may have the same for their words, and the oldest batches leave with what could not be read of them.
    pub fn wait_no_more(&self) {
        self.hurries.store(true, Ordering::Relaxed);
    }

    fn hurries(&self) -> bool {
        self.hurries.load(Ordering::Relaxed)
    }

    /// Has the file say where all is that this run gave it, so that the next start needn't look for it. Whether there is no more to do.
    fn end(&self) -> bool {
        while self.list(1) {}
        let mut new = self.new.lock();
        if new.leaving.is_some() || new.merges || !self.file.ready() {
            return self.file.size() == 0;
        }
        if let Some(head) = new.ring.ends() {
            self.file.hand(Vec::from([put_head(head)]));
        }
        true
    }

    /// Has a [`Listing`] written of the newest batches that none has, if there are at least so many records in them. Whether it did.
    fn list(&self, least: usize) -> bool {
        let mut new = self.new.lock();
        let settled = new.settle(self.file, self.most_rows);
        let count = new.unlisted.records.len();
        let is_away = new.leaving.is_some() || new.merges;
        let has_room = new.ring.free() >= Listing::blocks(count) && self.file.room();
        if count < least.max(1) || new.busy || is_away || !has_room || !self.file.ready() {
            return false;
        }
        let end = new.ring.end();
        let list = new.unlisted.split(end);
        let placed = new.ring.place(Listing::blocks(list.records.len()));
        new.busy = true;
        drop(new);
        drop(settled);
        let written = placed.and_then(|placed| Some((list.written(placed.place)?, placed)));
        let mut new = self.new.lock();
        let mut acts = Vec::with_capacity(3);
        if let Some((bytes, placed)) = written {
            new.unlisted.before = Some(placed.place);
            acts.extend(placed.head.map(put_head));
            let to = self.blocks.at(placed.place);
            acts.push(Act::Write { to, bytes });
            acts.push(put_head(new.ring.listed_at(placed.place)));
        } else {
            // The next start reads these by itself, and so all behind them.
            new.unlisted.give_up();
        }
        drop(new);
        let is_written = !acts.is_empty();
        if is_written {
            self.file.hand(acts);
        }
        self.new.lock().busy = false;
        is_written
    }

    /// For a vCPU that has nothing to do: hands over a little of the pages that got nothing for `age`, so that a machine that
    /// is ended without a word leaves nearly all of them in the file. `now` is a time in the unit of `age`. Whether it did.
    /// It frees a little of what had to go before.
    ///
    /// Its timer waits meanwhile, so it doesn't wait for one that has the lock and stands still. If that is so each time, those with work do all this.
    pub fn rest(&self, now: u64, age: u64) -> bool {
        if !self.rested.load(Ordering::Relaxed) {
            self.rested.store(true, Ordering::Relaxed);
        }
        if self.going.free(FREED_AT_REST)
            || self.forgotten.free(FREED_AT_REST)
            || self.unknown.free(FREED_AT_REST)
            || self.parted.free(FREED_AT_REST)
            || self.left.free(FREED_AT_REST)
        {
            return true;
        }
        if self.wanted.is_done(now, age.saturating_mul(FIRST)) {
            self.note_wanted();
            // Behind what a user waits for.
            self.new.lock().has_old = true;
        }
        // Whoever sleeps often asks often, and mostly there is nothing: that costs one look.
        if now < self.next_rest.load(Ordering::Relaxed) {
            return false;
        }
        let Some(mut new) = self.new.lock_soon() else {
            self.rested.store(false, Ordering::Relaxed);
            return false;
        };
        let settled = new.settle(self.file, self.most_rows);
        if now.saturating_sub(new.mark.0) >= age {
            new.old = new.mark.1;
            new.mark = (now, [new.batch.ages, new.known.ages]);
        }
        let mut old = new.old;
        // So much is not left for a vCPU with work.
        if new.batch.size() >= self.held / 2 {
            old[UNITS] = u64::MAX;
        }
        let is_due = |which: &usize| new.batch_of(*which).has_from(old[*which]);
        let due = [UNITS, KNOWN].into_iter().find(is_due);
        let is_short = !new.busy && new.most_waiting != 0 && !new.ring.has_free(SPARE);
        // By turns with what is due.
        let frees = is_short && (due.is_none() || !new.freed);
        if frees {
            (new.busy, new.freed) = (true, true);
        } else if due.is_none()
            && !new.has_merge(self.rows)
            && new.refused.is_empty()
            && !new.has_old
        {
            self.next_rest.store(new.mark.0 + age, Ordering::Relaxed);
        }
        drop(new);
        drop(settled);
        if frees {
            let did = self.let_go();
            self.new.lock().busy = false;
            return did;
        }
        due.is_some_and(|which| self.hand_over(which, 0, old[which], PIECE, Who::Rests))
            || self.list(Listing::RECORDS)
            || self.merge()
            || self.offer()
            || self.part()
    }

    /// Gives the disk back what the units of older translators take in the file, a little at a time. Whether it did something.
    ///
    /// Those of this one stay, and of the one before it: a machine that was suspended with that may go on, and a user may go back to it. What
    /// any monitor may use stays as well. Whoever still knows of a batch that went finds zeros there, whose sum is none of a record's, so
    /// it makes the units anew: a machine that goes on with an older monitor, one that ended before a head said so, or this one. If the power
    /// fails, and the disk has the head but not all that was to go before it, that stays until the ring comes round.
    fn part(&self) -> bool {
        let mut new = self.new.lock();
        let is_away = new.leaving.is_some() || new.merges;
        if !new.has_old || new.busy || is_away || !self.file.ready() || !self.file.room() {
            return false;
        }
        let Some((stay, places)) = new.ring.old() else {
            new.has_old = false;
            return false;
        };
        // What this run has written is its own.
        let end = places.end.min(self.since);
        new.busy = true;
        drop(new);
        let (mut at, mut is_done) = (places.start, false);
        let mut gone: Vec<Range<u64>> = Vec::new();
        for _ in 0..OLD {
            if at >= end {
                // The next start sees to what isn't in the table yet.
                is_done = true;
                break;
            }
            match Index::look(self.file, self.blocks, at) {
                Ok(index) if stay.contains(&translator(&index.identity)) => {
                    is_done = true;
                    break;
                }
                Ok(index) => {
                    let next = end.min(at + (index.len / ALIGN) as u64);
                    match gone.last_mut() {
                        _ if [PROFILES, LISTS].contains(&index.identity) => {}
                        Some(last) if last.end == at => last.end = next,
                        _ => gone.push(at..next),
                    }
                    at = next;
                }
                // Torn, left over before the ring began again, or given back by a run that couldn't say so any more.
                Err(Miss::Gone) => at += 1,
                Err(Miss::Late) => break,
            }
        }
        let pieces = gone
            .iter()
            .flat_map(|gone| self.blocks.pieces(gone.clone()));
        let pieces = pieces.filter(|piece| !piece.is_empty());
        let mut acts: Vec<Act> = pieces.map(Act::GiveBack).collect();
        let mut new = self.new.lock();
        new.ring.part(at);
        if is_done {
            new.has_old = false;
            acts.push(put_head(new.ring.parted()));
        }
        drop(new);
        let did = !acts.is_empty() || at > places.start;
        if !acts.is_empty() {
            self.file.hand(acts);
        }
        self.new.lock().busy = false;
        did
    }

    /// Has the units of a page go to the file that aren't on their way there, if they are at hand still and there is room now, but for
    /// those that the file has. Whether it had one to look at, and what the file has of that page isn't late. If there is no memory to
    /// look the second time either, they are given up: the pages behind it want their turn.
    fn offer(&self) -> bool {
        let mut gone = self.going.gone();
        let mut new = self.new.lock();
        if new.batch.size() >= new.most_waiting / 2 {
            return false;
        }
        let Some((page, refused)) = new.refused.pop_first() else {
            return false;
        };
        let its = |place: &&Place| place.age >= NEW && !place.optimized;
        let places = new.page(&page, &mut gone.lists).map(|its| &its.places);
        let words = places.map_or(0, |all| {
            let words = all.iter().filter(its).map(|place| bit(place.made.0.into()));
            words.fold(0, |all, word| all | word)
        });
        drop(new);
        if words == 0 {
            return true;
        }
        let of_page = |new: &mut New, gone: &mut Vec<_>, _| {
            new.page(&page, gone)
                .map_or_else(Vec::new, |its| its.places.clone())
        };
        let (places, late) = self.read(page, words, &mut gone.lists, of_page);
        let mut new = self.new.lock();
        if let Some(why) = late.filter(|_| !self.hurries()) {
            let is_short = why == Late::Short;
            if is_short && refused.was_short {
                return true;
            }
            let its = new.refused.entry(page).or_default();
            its.count += refused.count;
            its.was_late = true;
            its.was_short |= is_short;
            // A vCPU at rest has the time for it, and perhaps nobody asks for units any more.
            new.owed = new.owed.saturating_sub(WORTH);
            return false;
        }
        let of_file = places.iter().filter(|place| place.age < NEW);
        let of_file: BTreeSet<Made> = of_file.map(|place| place.made).collect();
        let is_known = |place: &Place| {
            let mut its = places_of(&place.unit, 0, false);
            its.any(|Place { made, .. }| {
                // One for the same word is as good, though it may be made from more or fewer words: it would have been taken.
                let any = (made.0, 0)..=(made.0, u32::MAX);
                of_file.contains(&made) || refused.was_late && of_file.range(any).next().is_some()
            })
        };
        let places = places.iter().filter(its);
        let places: Vec<Place> = places.filter(|place| !is_known(place)).cloned().collect();
        if !places.is_empty() {
            new.add_again(&page, &places, &[], None);
        }
        new.tally.lost = new.tally.lost.saturating_sub(refused.count);
        true
    }

    /// Has a few more rows go to the table, if enough wait for that. Whether it did.
    fn merge(&self) -> bool {
        let mut forgotten = self.forgotten.gone();
        let mut new = self.new.lock();
        let settled = new.settle(self.file, self.most_rows);
        let is_away = new.leaving.is_some() || new.merges;
        if new.busy || is_away || !self.file.ready() || !self.file.room() {
            return false;
        }
        let its = new.merge.take();
        let Some(mut merge) = its.or_else(|| new.begin(self.rows, self.table.shape())) else {
            return false;
        };
        new.busy = true;
        new.turn = false;
        let first = new.ring.first();
        drop(new);
        drop(settled);
        let mut is_done = false;
        let mut is_late = false;
        let mut written = Vec::new();
        let act = match merge.step(self.file, &self.table, first) {
            Step::Blocks(blocks) => {
                let filter = &mut self.new.lock().filter;
                let act = |block: Write| {
                    filter.put(block.slot, &block.line);
                    written.push((block.slot, block.rows));
                    block.act
                };
                blocks.into_iter().map(act).collect()
            }
            Step::Filter(blocks) => {
                let from = blocks.start;
                let bytes = self.new.lock().filter.bytes(blocks);
                Vec::from([Filter::write(self.table.shape(), from, bytes)])
            }
            Step::Wider(wide) => {
                let ring = &mut self.new.lock().ring;
                let has = Has { wide, ..ring.has() };
                self.wide.store(wide, Ordering::Release);
                Vec::from([put_head(ring.merged(0, has))])
            }
            Step::Done { to, has } => {
                is_done = true;
                let New { ring, unlisted, .. } = &mut *self.new.lock();
                unlisted.merged(to);
                // The first one of all makes it one.
                self.wide.store(has.wide, Ordering::Release);
                Vec::from([put_head(ring.merged(to, has))])
            }
            Step::Late => {
                is_late = true;
                Vec::new()
            }
        };
        if !is_late {
            self.file.hand(act);
            // Nobody may keep what was read before that.
            self.table.written(written);
        }
        let mut new = self.new.lock();
        new.busy = false;
        new.merges = !is_late;
        if is_done {
            let rows = take(&mut new.merging);
            new.leaves = 0;
            drop(new);
            drop(merge);
            forgotten.lists.extend(Arc::into_inner(rows));
        } else {
            new.merge = Some(merge);
        }
        !is_late
    }

    /// Hands a batch of some `most` bytes over if there are `least` and the one before is done with: of the pages that got nothing
    /// after `age`. Whether it did.
    fn hand_over(&self, which: usize, least: usize, age: u64, most: usize, who: Who) -> bool {
        if self.list(2 * Listing::RECORDS) {
            return true;
        }
        let mut new = self.new.lock();
        let settled = new.settle(self.file, self.most_rows);
        // If no vCPU ever rests, one with work does it: by turns with the batches, and before them if there is no room for their rows.
        // The next start has no room for more either, and would not find what came last. In a hurry that is still more than none of it.
        let rows = new.leaves + new.rows + new.batch_of(which).records;
        let is_full = rows >= self.most_rows;
        let has_merge = new.has_merge(self.rows) && !self.hurries();
        let is_late = (is_full || new.rows >= 2 * self.rows) && has_merge;
        // If no vCPU rests, or not enough, those with work do it all.
        let is_much = new.batch.size() >= new.most_waiting / 4 * 3;
        let reads = who == Who::Rests || is_much || !self.rested.load(Ordering::Relaxed);
        if !reads && (is_late && is_full || !new.ring.has_free(LEAST)) {
            return false;
        }
        if reads && is_late && (replace(&mut new.turn, true) || is_full) {
            drop(new);
            drop(settled);
            return self.merge();
        }
        let batch = new.batch_of(which);
        let due = batch.has_from(age) && batch.size() >= least;
        // What is still on its way counts, not what the file says now: it may be there since a moment ago, and nobody has noted it yet.
        let is_away = new.leaving.is_some() || new.merges;
        if !due || new.busy || is_away || !self.file.ready() {
            return false;
        }
        let has_room = self.file.room();
        if !has_room && !self.hurries() {
            drop(new);
            drop(settled);
            // What can be had again goes first. If that isn't enough, this waits until others have given some back.
            return self.has_room();
        }
        // As the machine ends nobody else needs what is always left free, and so little at a time takes a small part of that.
        let most = if has_room { most } else { most.min(PIECE) };
        new.busy = true;
        if who == Who::Works {
            self.rested.store(false, Ordering::Relaxed);
        }
        let is_short = reads && !new.ring.has_free(SPARE);
        // What the batch takes, or a little more, is there before it is made, as what making room needs may be late.
        let needs = (new.batch_of(which).size().min(most) + PIECE) / ALIGN;
        if is_short && (!replace(&mut new.freed, true) || new.ring.free() < needs as u64) {
            drop(new);
            drop(settled);
            let did = self.let_go();
            self.new.lock().busy = false;
            return did;
        }
        new.freed = false;
        let batch = Arc::new(new.batch_of(which).split(most, age));
        new.leaving = Some(Leaving {
            batch: batch.clone(),
            place: None,
            records: Vec::new(),
        });
        drop(new);
        drop(settled);
        let identity = &self.identities[which];
        // To make one unit of a page's and the sums take long, so others have the lock meanwhile. It takes memory that can't
        // be refused, too.
        let written = batch.written(identity, self.start);
        // Mostly it lacks a large block, and a piece needs none.
        let is_last = most <= PIECE && self.hurries();
        let is_too_large = written.is_none() && !is_last;
        let why = if is_last { Miss::Gone } else { Miss::Late };
        let handed = written.ok_or(why).and_then(|written| {
            let placed = self.place(written.blocks())?;
            let place = placed.place;
            Ok((place, self.hand(which, &placed, written)))
        });
        let mut new = self.new.lock();
        let new = &mut *new;
        new.busy = false;
        match (&mut new.leaving, handed) {
            (Some(leaving), Ok((place, records))) => {
                leaving.place = Some(place);
                leaving.records = records;
                return true;
            }
            (_, Err(Miss::Late)) => {
                new.leaving = None;
                let part = Arc::into_inner(batch);
                debug_assert!(part.is_some(), "somebody else has the batch");
                if let Some(mut part) = part {
                    for page in &new.unplaced {
                        let words = new.outdated.get(page).into_iter().flatten();
                        let words = words.filter(|its| its.1 == u64::MAX);
                        words.for_each(|(word, _)| part.outdate(page, *word));
                    }
                    new.batch_of(which).join(part);
                }
            }
            _ => {
                new.leaving = None;
                new.tally.dropped += batch.count();
            }
        }
        let end = new.ring.end();
        new.settle_outdated(end);
        !is_too_large || most > PIECE && self.hand_over(which, least, age, PIECE, who)
    }

    /// Has a batch of units, or of what is known of pages, written to its place. Returns its records as the table knows them.
    fn hand(&self, which: usize, placed: &Placed, written: Written) -> Vec<Record> {
        // Below 2^32: see `Ring`.
        let written = written.at(placed.place as u32);
        let mut acts = Vec::with_capacity(4);
        acts.extend(placed.head.map(put_head));
        acts.push(Act::Write {
            to: self.blocks.at(placed.place),
            bytes: written.bytes,
        });
        // These go next, and their index is read then, and what is still used.
        let next = {
            let ring = &self.new.lock().ring;
            let is_near = !ring.has_free(SPARE + SPARE / 8);
            let end = ring.end().min(ring.first() + NEXT);
            is_near.then_some(ring.first()..end)
        };
        let pieces = next.map(|next| self.blocks.pieces(next));
        let pieces = pieces.into_iter().flatten();
        acts.extend(pieces.filter(|piece| !piece.is_empty()).map(Act::ReadAhead));
        self.file.hand(acts);
        let place = self.store.places[which];
        let records = written.records.into_iter();
        records.map(|record| record.salted(place)).collect()
    }

    /// Finds a place for a batch, and has as many of the oldest go as that takes, unless what they need for that is late. For who made
    /// [`New::busy`] true.
    fn place(&self, blocks: u64) -> Result<Placed, Miss> {
        loop {
            let mut new = self.new.lock();
            if let Some(placed) = new.ring.place(blocks) {
                return Ok(placed);
            }
            if new.ring.first() == new.ring.end() {
                return Err(Miss::Gone);
            }
            drop(new);
            if !self.let_go() {
                return Err(Miss::Late);
            }
        }
    }

    /// Has the oldest batch leave the file, or a part of it be looked at for that. What this run has used of it goes there once more, and
    /// so does what was worth more than others, unless many starts had no use for it. Each page does so once in a run, or a file that
    /// is full would be written for ever. Whether it did something: not if what it needs is late. For who made [`New::busy`] true.
    fn let_go(&self) -> bool {
        let (first, end, oldest) = {
            let mut new = self.new.lock();
            (new.ring.first(), new.ring.end(), new.oldest.take())
        };
        let mut oldest = match oldest.map_or_else(|| self.oldest(first, end), Ok) {
            Ok(oldest) => oldest,
            Err(Miss::Late) if self.hurries() => {
                let mut new = self.new.lock();
                let next = end.min(first + NEXT);
                new.ring.leave(next);
                new.tally.unseen += next - first;
                return next > first;
            }
            Err(Miss::Late) => return false,
            Err(Miss::Gone) => {
                // There is a torn one, or what was left over before the ring began again.
                let to = end.min(first + NEXT);
                let is_none = |place: &u64| {
                    let index = Index::look(self.file, self.blocks, *place);
                    matches!(index, Err(Miss::Gone)) || index.is_err() && self.hurries()
                };
                let next = (first..to).find(|place| !is_none(place)).unwrap_or(to);
                self.new.lock().ring.leave(next);
                return next > first;
            }
        };
        let saved = self.save_from(&mut oldest);
        let mut new = self.new.lock();
        if saved == Ok(true) {
            new.ring.leave(oldest.end);
        } else {
            new.oldest = Some(oldest);
        }
        saved.is_ok()
    }

    /// The batch at `first`, if there is a whole one.
    fn oldest(&self, first: u64, end: u64) -> Result<Oldest, Miss> {
        let index = Index::look(self.file, self.blocks, first)?;
        let its = self
            .identities
            .iter()
            .position(|its| *its == index.identity);
        Ok(Oldest {
            end: end.min(first + (index.len / ALIGN) as u64),
            place: first,
            which: its,
            seen: 0,
            was_short: false,
            index,
        })
    }

    /// Saves some pages of what is about to leave. Whether that was all. What there is no memory for the second time either leaves with the
    /// batch: a page may have more than there ever is, and nothing would leave before it.
    fn save_from(&self, oldest: &mut Oldest) -> Result<bool, Late> {
        let Some(which) = oldest.which else {
            return Ok(true);
        };
        let (now, batch) = (self.start, oldest.place);
        let mut last = None;
        let mut saved = 0;
        let mut records = oldest.index.records(batch).skip(oldest.seen);
        while saved < SAVED {
            let Some((record, start)) = records.next() else {
                return Ok(true);
            };
            oldest.seen += 1;
            let is_used = batch >= self.since || self.store.is_used(record.page);
            let is_dear = record.kind() != Some(Kind::Quick) && now.saturating_sub(start) < STARTS;
            let page = record.key();
            if !(is_used || is_dear) || last == Some(page) {
                continue;
            }
            last = Some(page);
            {
                let mut new = self.new.lock();
                // More than new ones have, or those that are used would go for them. It hardly grows: as much is written as leaves.
                let has_room = new.batch_of(which).size() < new.most_waiting / 2 * 3;
                new.tally.left += u64::from(!has_room && !new.again[which].contains(&page));
                if !has_room || !new.again[which].insert(page) {
                    continue;
                }
            }
            saved += 1;
            let from = self.sources(&page, which);
            let start = (!is_used).then_some(start);
            let was_short = take(&mut oldest.was_short);
            let is_given_up = |why| why == Late::Short && was_short || self.hurries();
            // The next one to come begins with this page.
            let mut wait = |why| {
                self.new.lock().again[which].remove(&page);
                oldest.seen -= 1;
                oldest.was_short = why == Late::Short;
                Err(why)
            };
            if which == KNOWN {
                let profile = match self.read_profile(&from) {
                    Ok(profile) => profile,
                    Err(why) if is_given_up(why) => {
                        self.new.lock().tally.left += 1;
                        None
                    }
                    Err(why) => return wait(why),
                };
                if let Some(profile) = profile {
                    let mut new = self.new.lock();
                    if new.known.profile(&page).is_none() {
                        new.known.add_profile(page.0, page.1, profile);
                        new.known.used_by(&page, start);
                    }
                }
            } else {
                let (mut its, _) = self.page(&from);
                let (read, late) = self.read_units(&its.wanted(ALL), from.first);
                let (regions, are_late) = self.read_regions(&from);
                let late = late.max(are_late);
                let late = late.max(from.is_late.then_some(Late::Away));
                if let Some(why) = late.filter(|why| !is_given_up(*why)) {
                    return wait(why);
                }
                its.put(&read, &from.outdated);
                let places = its.places;
                let mut new = self.new.lock();
                new.tally.left += u64::from(late.is_some());
                new.add_again(&page, &places, &regions, start);
            }
        }
        Ok(false)
    }
}

/// The write that a head takes.
fn put_head((to, head): (usize, impl AsRef<[u8]>)) -> Act {
    let mut bytes = Vec::with_capacity(ALIGN);
    bytes.extend(head.as_ref());
    bytes.resize(ALIGN, 0);
    Act::Write { to, bytes }
}

/// Where a unit is found.
fn places_of(
    unit: &Image,
    age: u32,
    optimized: bool,
) -> impl ExactSizeIterator<Item = Place> + Clone {
    let from = unit.view().notes().source.number();
    // No page has 65,536 words.
    unit.view().entries().map(move |entry| Place {
        made: (entry.word as u16, from),
        age,
        optimized,
        unit: unit.clone(),
    })
}

/// The bytes that a page's units take at hand: the records that they are in, and their places. `None`: there is no memory to tell.
fn taken(places: &[Place]) -> Option<usize> {
    let mut records = Vec::new();
    records.try_reserve_exact(places.len()).ok()?;
    records.extend(places.iter().map(|place| place.unit.record()));
    records.sort_unstable_by_key(|record| Arc::as_ptr(record).addr());
    records.dedup_by(|a, b| Arc::ptr_eq(a, b));
    let records: usize = records.iter().map(|record| block(record.as_slice())).sum();
    Some(NODE + records + block(places))
}

/// Puts a place before the others like it for its word, unless there are enough, it is there, or there is no memory for it. One that
/// was made with more care takes the place of the last.
fn put_first(places: &mut Vec<Place>, place: Place) {
    let word = place.made.0;
    let mut first = places.partition_point(|place| place.made.0 < word);
    let last = places.partition_point(|place| place.made.0 <= word);
    if places[first..last].first().is_some_and(|its| its.optimized) {
        if place.optimized {
            places[first] = place;
            return;
        }
        first += 1;
    } else if place.optimized {
        if places.try_reserve(1).is_ok() {
            places.insert(first, place);
        }
        return;
    }
    let others = &places[first..last];
    let new = others.len() < FOR_A_WORD && others.iter().all(|other| other.made != place.made);
    if new && places.try_reserve(1).is_ok() {
        places.insert(first, place);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use alloc::vec;
    use core::iter::{from_fn, once};
    use core::ops::Range;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Barrier, Mutex};
    use std::thread::ThreadId;

    use super::super::tests::{IDENTITY, WORDS, full, records, units};
    use super::super::{InMemory, LISTS, MAGIC, Part, ring};
    use super::*;
    use unit::{EntryPoint, FlagsAt, MapId, Row, Unit};

    const SIZE: usize = 128 << 20;

    /// A file in memory.
    struct Disk {
        file: InMemory,
        /// The batches with units that this run wrote.
        added: Mutex<Vec<Vec<u8>>>,
        busy: AtomicBool,
        no_room: AtomicBool,
        /// There are so many bytes for what is read at once, and never more for one piece than this.
        memory: AtomicUsize,
        longest: AtomicUsize,
        /// It writes nothing.
        fails: AtomicBool,
        /// A list is done after some have asked, of each four another number, and so many are still to ask.
        is_late: AtomicBool,
        lists: AtomicUsize,
        comes: AtomicUsize,
        /// How often it was read, and how often for a page that it didn't have.
        reads: AtomicUsize,
        vain: AtomicUsize,
        /// This thread stops before its next read, and goes on when somebody has come to the gate twice.
        stops: Mutex<Option<ThreadId>>,
        gate: Barrier,
        /// What a vCPU looks for is late the first time, by pieces of the file, and `came` has those that were asked for.
        is_slow: AtomicBool,
        came: Mutex<BTreeSet<usize>>,
        /// All that a vCPU looks for is late for ever.
        is_stuck: AtomicBool,
        /// What the host was to read ahead.
        ahead: Mutex<Vec<Range<usize>>>,
        /// The time in microseconds, if it has a clock. Till `comes_at` all that a vCPU looks for is late, and so often it was.
        now: Mutex<Option<u64>>,
        comes_at: AtomicU64,
        lates: AtomicUsize,
    }

    impl Default for Disk {
        fn default() -> Disk {
            Disk::new(SIZE)
        }
    }

    impl File for Disk {
        fn size(&self) -> usize {
            self.file.size()
        }
        fn read(&self, at: usize, to: &mut [u8]) -> bool {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let its = Some(std::thread::current().id());
            let stops = self.stops.lock().unwrap().take_if(|who| Some(*who) == its);
            if stops.is_some() {
                self.gate.wait();
                self.gate.wait();
            }
            self.file.read(at, to)
        }
        fn now(&self) -> Option<u64> {
            *self.now.lock().unwrap()
        }
        fn look(&self, parts: &mut [Part]) {
            if self.now().unwrap_or(0) < self.comes_at.load(Ordering::Relaxed) {
                // They are late as they come.
                self.lates.fetch_add(1, Ordering::Relaxed);
                return;
            }
            for part in parts {
                let is_new = |piece| self.came.lock().unwrap().insert(piece);
                let pieces = part.at / PIECE..(part.at + part.bytes.len()).div_ceil(PIECE);
                let is_late = self.is_slow.load(Ordering::Relaxed)
                    && pieces.filter(|piece| is_new(*piece)).count() > 0;
                part.had = if is_late || self.is_stuck.load(Ordering::Relaxed) {
                    Err(Miss::Late)
                } else if self.read(part.at, &mut part.bytes) {
                    Ok(())
                } else {
                    Err(Miss::Gone)
                };
            }
        }
        fn memory(&self, len: usize) -> Option<Vec<u8>> {
            if len > self.longest.load(Ordering::Relaxed) {
                return None;
            }
            let takes = |left: usize| left.checked_sub(len);
            let had = (self.memory).try_update(Ordering::Relaxed, Ordering::Relaxed, takes);
            had.is_ok().then(|| vec![0; len])
        }
    }

    impl Sink for Disk {
        fn ready(&self) -> bool {
            let one_less = |still: usize| still.checked_sub(1);
            let is_late = (self.comes).try_update(Ordering::Relaxed, Ordering::Relaxed, one_less);
            is_late.is_err() && !self.busy.load(Ordering::Relaxed)
        }
        fn took(&self) -> bool {
            !self.fails.load(Ordering::Relaxed)
        }
        fn hand(&self, acts: Vec<Act>) {
            let lists = self.lists.fetch_add(1, Ordering::Relaxed);
            if self.is_late.load(Ordering::Relaxed) {
                self.comes.store(lists % 4, Ordering::Relaxed);
            }
            assert!(acts.len() <= 64);
            for act in &acts {
                if let Act::ReadAhead(range) = act {
                    self.ahead.lock().unwrap().push(range.clone());
                }
                if let Act::Write { bytes, .. } = act
                    && bytes.starts_with(&MAGIC)
                    && !bytes[MAGIC.len()..].starts_with(&LISTS)
                {
                    self.added.lock().unwrap().push(bytes.clone());
                }
            }
            if self.took() {
                self.file.hand(acts);
            }
        }
        fn room(&self) -> bool {
            !self.no_room.load(Ordering::Relaxed)
        }
    }

    impl Disk {
        fn new(size: usize) -> Disk {
            Disk {
                file: InMemory::new(size),
                added: Mutex::default(),
                busy: AtomicBool::new(false),
                no_room: AtomicBool::new(false),
                memory: AtomicUsize::new(usize::MAX),
                longest: AtomicUsize::new(usize::MAX),
                fails: AtomicBool::new(false),
                is_late: AtomicBool::new(false),
                lists: AtomicUsize::new(0),
                comes: AtomicUsize::new(0),
                reads: AtomicUsize::new(0),
                vain: AtomicUsize::new(0),
                stops: Mutex::new(None),
                gate: Barrier::new(2),
                is_slow: AtomicBool::new(false),
                is_stuck: AtomicBool::new(false),
                came: Mutex::default(),
                ahead: Mutex::default(),
                now: Mutex::default(),
                comes_at: AtomicU64::new(0),
                lates: AtomicUsize::new(0),
            }
        }

        fn restarted(self) -> Disk {
            Disk {
                file: self.file,
                ..Disk::new(0)
            }
        }
    }

    /// With the units themselves.
    impl Kept<'_> {
        fn put(&self, page: PageDigest, ctx: Ctx, word: u32, unit: &Unit, words: &[u32]) {
            self.add(page, ctx, word, &Image::new(unit, words).unwrap());
        }

        fn get(&self, page: PageDigest, ctx: Ctx, word: u32, words: &[u32]) -> Option<Unit> {
            self.unit(page, ctx, word, words)?.unit()
        }
    }

    fn units_of(disk: &Disk) -> usize {
        let place = Store::open(disk, &wanted(&IDENTITY), usize::MAX)
            .store
            .places[UNITS];
        let its = records(disk);
        let its = its.iter().filter(|record| !record.is_profile());
        let page = |record: &Record| {
            let page = record.page.0.reverse_bits() ^ place;
            (PageDigest(page), record.ctx)
        };
        let pages: BTreeSet<Page> = its.map(page).collect();
        let records = pages
            .into_iter()
            .flat_map(|(page, ctx)| units(disk, page, ctx));
        let units = records.map(|record| Image::all_of(&Arc::new(record), 0).count());
        units.sum()
    }

    /// The table gets rows as soon as there are so many.
    const fn few_rows(rows: usize) -> Room {
        Room {
            index: 4 * rows * WAITS,
            ..ROOM
        }
    }

    const PAGE: PageDigest = PageDigest(1);
    const AT_HAND: usize = 12 * BATCH;
    const WAITING: usize = 4 * BATCH;
    const ROOM: Room = Room {
        at_hand: AT_HAND,
        waiting: WAITING,
        index: AT_HAND,
        profiles: AT_HAND,
        regions: AT_HAND,
        entries: AT_HAND,
        table: AT_HAND,
    };

    fn of_these(set: impl FnOnce(&mut Why)) -> Why {
        let mut why = Why::default();
        set(&mut why);
        why
    }

    /// So many times in a row a vCPU at rest found nothing to do.
    fn rest_long(kept: &Kept<'_>) {
        let mut idle = 0;
        for now in 1.. {
            idle = if kept.rest(now * 1000, 10) {
                0
            } else {
                idle + 1
            };
            if idle == 200 {
                break;
            }
        }
    }

    #[test]
    fn what_comes_late_from_the_disk_is_found_then_and_nothing_is_in_the_file_twice() {
        const PAGES: Range<u64> = 0..200;
        let of = |page: u64| Ctx(page as u32 % 3);
        let disk = Disk::default();
        let mut other = full(4);
        other.entries.retain_mut(|entry| {
            entry.word = 10;
            true
        });
        other.entries.truncate(1);
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        for page in PAGES {
            kept.put(PageDigest(page), of(page), 3, &full(0), &WORDS);
            rest_long(&kept);
        }
        while !kept.save() {}
        let had = units_of(&disk);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        disk.is_slow.store(true, Ordering::Relaxed);
        let mut late = 0;
        for page in PAGES {
            let key = PageDigest(page);
            // It goes without, and makes what it needs by itself: what the file has as well, and one more.
            if kept.get(key, of(page), 3, &WORDS).is_none() {
                late += 1;
                kept.put(key, of(page), 3, &full(0), &WORDS);
            }
            assert!(kept.get(key, of(page), 3, &WORDS).is_some());
            if kept.get(key, of(page), 10, &WORDS).is_none() {
                kept.put(key, of(page), 10, &other, &WORDS);
            }
            assert!(kept.get(key, of(page), 10, &WORDS).is_some());
        }
        assert!(late > 0, "nothing was late");
        rest_long(&kept);
        assert_eq!(kept.tally().lost, 0, "all found their way to the file");
        while !kept.save() {}
        drop(kept);
        let disk = disk.restarted();
        assert_eq!(units_of(&disk), had + 200, "{late} were late");
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        for page in PAGES {
            for word in [3, 10] {
                assert!(kept.get(PageDigest(page), of(page), word, &WORDS).is_some());
            }
        }
    }

    #[test]
    fn a_start_has_the_host_read_what_the_last_one_wanted_first_and_what_is_newer() {
        const MIB: usize = 1 << 20;
        let mut disk = Disk::default();
        let mut unit = full(0);
        unit.code.resize(1 << 16, 0x90);
        {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            for page in 0..400 {
                kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
                while !kept.save() {}
            }
        }
        // Until a start has wanted something, nobody has noted what one wants.
        let most = [usize::MAX, 8 * MIB, 8 * MIB, 8 * MIB];
        let pages = [0..0, 100..130, 100..130, 300..310, 300..310];
        for ((before, wanted), most) in pages.iter().zip(&pages[1..]).zip(most) {
            disk = disk.restarted();
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            let ranges = take(&mut *disk.ahead.lock().unwrap());
            let bytes: usize = ranges.iter().map(ExactSizeIterator::len).sum();
            assert!(
                bytes <= most && (most != usize::MAX || bytes > 25 * MIB),
                "{bytes}"
            );
            let pieces = ranges
                .iter()
                .flat_map(|its| its.start / PIECE..its.end.div_ceil(PIECE));
            disk.came.lock().unwrap().extend(pieces);
            disk.is_slow.store(true, Ordering::Relaxed);
            for page in before.clone() {
                let its = kept.get(PageDigest(page), Ctx(0), 3, &WORDS);
                assert!(its.is_some(), "{page} of {before:?}");
            }
            disk.is_slow.store(false, Ordering::Relaxed);
            for page in wanted.clone() {
                kept.get(PageDigest(page), Ctx(0), 3, &WORDS).unwrap();
            }
            kept.put(PageDigest(1000 + wanted.start), Ctx(0), 3, &unit, &WORDS);
            // Some of these have something else to do first.
            for minute in 0..100 {
                kept.rest(minute * FIRST, 1);
            }
            while !kept.save() {}
        }
    }

    #[test]
    fn a_machine_that_goes_on_has_a_note_of_its_own_and_leaves_the_starts_alone() {
        use Begins::{Anew, FromAState};
        let mut unit = full(0);
        unit.code.resize(1 << 16, 0x90);
        let mut disk = Disk::default();
        {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            for page in 0..400 {
                kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
                while !kept.save() {}
            }
        }
        // How a run begins, what is read for it and what is not, and what it wants itself.
        let [start, first, second] = [100..130, 200..210, 300..310];
        let runs: [(Begins, &[_], &[_], _); 6] = [
            (Anew, &[], &[], &start),
            // Nobody has gone on yet: as for a start.
            (FromAState, &[&start], &[&second], &first),
            (FromAState, &[&first, &start], &[&second], &second),
            (FromAState, &[&second, &start], &[&first], &second),
            (Anew, &[&start], &[&first, &second], &start),
            (FromAState, &[&second, &start], &[&first], &first),
        ];
        for (number, (begins, its, others, wanted)) in runs.into_iter().enumerate() {
            disk = disk.restarted();
            let kept = Kept::open_for(begins, &disk, IDENTITY, ROOM, Waits::SPINNING);
            let pieces = take(&mut *disk.ahead.lock().unwrap());
            let pieces = pieces
                .iter()
                .flat_map(|its| its.start / PIECE..its.end.div_ceil(PIECE));
            disk.came.lock().unwrap().extend(pieces);
            disk.is_slow.store(true, Ordering::Relaxed);
            let is_there = |page| kept.get(PageDigest(page), Ctx(0), 3, &WORDS).is_some();
            for page in others.iter().copied().flat_map(Range::clone) {
                assert!(!is_there(page), "{page}, run {number}");
            }
            for page in its.iter().copied().flat_map(Range::clone) {
                assert!(is_there(page), "{page}, run {number}");
            }
            disk.is_slow.store(false, Ordering::Relaxed);
            drop(kept);
            let kept = Kept::open_for(begins, &disk, IDENTITY, ROOM, Waits::SPINNING);
            for page in wanted.clone() {
                kept.get(PageDigest(page), Ctx(0), 3, &WORDS).unwrap();
            }
            for minute in 0..100 {
                kept.rest(minute * FIRST, 1);
            }
            while !kept.save() {}
        }
    }

    #[test]
    fn what_there_is_no_memory_for_is_found_later_and_is_not_in_the_file_twice() {
        const PAGES: Range<u64> = 0..20;
        let mut unit = full(4);
        unit.code.resize(PIECE / 2, 0x90);
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        for page in PAGES {
            kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
            while !kept.save() {}
        }
        drop(kept);
        let had = units_of(&disk);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        disk.memory.store(3 * PIECE, Ordering::Relaxed);
        let get = |page| kept.get(PageDigest(page), Ctx(0), 3, &WORDS);
        let made = PAGES.filter(|&page| {
            let is_made = get(page).is_none();
            if is_made {
                kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
            }
            is_made
        });
        let made: Vec<u64> = made.collect();
        assert!((14..=17).contains(&made.len()), "{made:?}");
        disk.memory.store(usize::MAX, Ordering::Relaxed);
        assert!(PAGES.into_iter().all(|page| get(page).is_some()));
        while !kept.save() {}
        drop(kept);
        assert_eq!(units_of(&disk.restarted()), had);
    }

    #[test]
    fn a_full_file_takes_new_ones_though_there_is_never_memory_for_an_old_one() {
        let mut large = full(0);
        large.code.resize(PIECE / 2, 0x90);
        let mut unit = full(0);
        unit.code.resize(PIECE / 4, 0x90);
        let disk = Disk::new(16 * BATCH);
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        disk.longest.store(PIECE / 3, Ordering::Relaxed);
        kept.put(PAGE, Ctx(0), 3, &large, &WORDS);
        for page in 1000..2000 {
            kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
            kept.rest(page, 6);
        }
        rest_long(&kept);
        assert_eq!(kept.tally().lost, 0);
        assert_eq!(kept.tally().left, 1);
        drop(kept);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        assert!(kept.get(PAGE, Ctx(0), 3, &WORDS).is_none());
        for page in 1990..2000 {
            let found = kept.get(PageDigest(page), Ctx(0), 3, &WORDS);
            assert!(found.is_some(), "{page}");
        }
    }

    #[test]
    fn a_page_that_there_is_never_memory_for_holds_no_other_up() {
        const PAGES: Range<u64> = 0..20;
        // The first one's is large.
        let unit = |page: u64| {
            let mut unit = full(0);
            let len = if page == 0 { PIECE / 2 } else { PIECE / 4 };
            unit.code.resize(len, 0x90);
            unit
        };
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        for page in PAGES {
            kept.put(PageDigest(page), Ctx(0), 3, &unit(page), &WORDS);
        }
        while !kept.save() {}
        drop(kept);
        let had = units_of(&disk);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        disk.longest.store(0, Ordering::Relaxed);
        for page in PAGES {
            let key = PageDigest(page);
            assert!(kept.get(key, Ctx(0), 3, &WORDS).is_none());
            kept.put(key, Ctx(0), 3, &unit(page), &WORDS);
        }
        assert_eq!(kept.tally().lost, 20);
        assert_eq!(kept.tally().why, of_these(|why| why.late = 20));
        disk.longest.store(PIECE / 3, Ordering::Relaxed);
        rest_long(&kept);
        assert_eq!(kept.tally().lost, 1);
        while !kept.save() {}
        drop(kept);
        assert_eq!(units_of(&disk.restarted()), had);
    }

    #[test]
    fn what_is_known_of_a_page_stays_as_long_as_it_is_late() {
        let profile = |byte: u8| Profile::new(&[byte; 9]).unwrap();
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        for page in 0..100 {
            kept.profiled(PageDigest(page), Ctx(0), &profile(1));
            rest_long(&kept);
        }
        while !kept.save() {}
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        disk.is_slow.store(true, Ordering::Relaxed);
        let mut late = Vec::new();
        for page in 0..100 {
            if kept.profile(PageDigest(page), Ctx(0)).is_none() {
                late.push(page);
                // Whoever knows of none begins anew. That is no more than what was there.
                kept.profiled(PageDigest(page), Ctx(0), &profile(2));
                assert_eq!(kept.profile(PageDigest(page), Ctx(0)), Some(profile(2)));
            } else {
                kept.profiled(PageDigest(page), Ctx(0), &profile(3));
            }
        }
        assert!(!late.is_empty() && late.len() < 100);
        rest_long(&kept);
        while !kept.save() {}
        drop(kept);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        for page in 0..100 {
            let its = profile(if late.contains(&page) { 1 } else { 3 });
            assert_eq!(kept.profile(PageDigest(page), Ctx(0)), Some(its), "{page}");
        }
    }

    #[test]
    fn what_one_run_adds_the_next_one_finds() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        kept.put(PAGE, Ctx(0), 3, &full(0), &WORDS);
        let mut other = full(4);
        other.entries.retain_mut(|entry| {
            entry.word += 1;
            entry.word == 10
        });
        kept.put(PAGE, Ctx(0), 10, &other, &WORDS);
        for word in [3, 9, 10] {
            kept.put(PAGE, Ctx(0), word, &full(8), &WORDS);
        }
        assert!(kept.save() && kept.save());
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let unit = |word, words: &[u32]| kept.get(PAGE, Ctx(0), word, words);
        // As one.
        let all = unit(3, &WORDS).unwrap();
        assert!(all.entries.iter().map(|entry| entry.word).eq([3, 9, 10]));
        assert_eq!(all.exits.len(), 2);
        assert_eq!(
            (unit(9, &WORDS), unit(10, &WORDS)),
            (Some(all.clone()), Some(all))
        );
        assert_eq!(unit(4, &WORDS), None, "it has no entry there");
        assert_eq!(kept.get(PAGE, Ctx(1), 3, &WORDS), None);
        let mut words = WORDS;
        words[5] += 1;
        assert_eq!(unit(3, &words), None);
        assert!(kept.save() && disk.added.lock().unwrap().is_empty());
    }

    #[test]
    fn a_unit_is_found_in_the_run_that_made_it() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let unit = |word, words: &[u32]| kept.get(PAGE, Ctx(0), word, words);
        assert_eq!(unit(3, &WORDS), None);
        kept.put(PAGE, Ctx(0), 3, &full(0), &WORDS);
        for _ in 0..2 {
            assert_eq!(unit(3, &WORDS), Some(full(0)));
            assert_eq!(unit(9, &WORDS), Some(full(0)), "another entry of it");
            assert!(kept.save());
        }
    }

    #[test]
    fn all_that_a_run_made_of_a_page_are_the_newest_for_each_word_that_fit() {
        /// With an entry at each of its words.
        fn unit(words: Range<u32>, code: u8) -> Unit {
            let entry = |word| EntryPoint { word, host: 0 };
            Unit {
                code: vec![code],
                entries: words.clone().map(entry).collect(),
                side: vec![Row {
                    host: 0,
                    word: words.start,
                    len: 1,
                    flags: FlagsAt::Saved,
                    map: MapId::PLAN,
                    commit: 0,
                    enter: false,
                }],
                used: once(words).collect(),
                ..Unit::default()
            }
        }
        let words: Vec<u32> = (0..100).collect();
        let mut other = words.clone();
        other[1] = 0;
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        assert_eq!(kept.get(PAGE, Ctx(0), 0, &words), None);
        // The first has another at each of its words, and one of the second's is left.
        let [first, second, third] = [unit(1..2, 1), unit(1..3, 2), unit(0..2, 3)];
        let single = |word| unit(word..word + 1, 4);
        for unit in [&first, &second, &third] {
            kept.put(PAGE, Ctx(0), unit.entries[0].word, unit, &words);
        }
        for word in 3..80 {
            kept.put(PAGE, Ctx(0), word, &single(word), &words);
        }
        let expected: Vec<Unit> = (3..80).rev().map(single).chain([third, second]).collect();
        let mut all = kept.all(PAGE, Ctx(0), None);
        let parts = from_fn(|| Some(all.some(&words)).filter(|some| !some.is_empty()));
        let parts: Vec<Vec<Image>> = parts.collect();
        assert!(parts.iter().all(|part| part.len() <= 32));
        let all = parts.concat();
        assert!(
            all.iter()
                .map(Image::unit)
                .eq(expected.iter().cloned().map(Some))
        );
        let mut others = kept.all(PAGE, Ctx(0), Some(&all[1]));
        assert!(
            others.some(&words)[..3]
                .iter()
                .map(Image::unit)
                .eq([79, 77, 76].map(|word| Some(single(word))))
        );
        let fit = kept.all(PAGE, Ctx(0), None).some(&other);
        let fit = fit.iter().map(Image::unit);
        assert!(
            fit.eq(expected[..32].iter().cloned().map(Some)),
            "the others are further on"
        );
        let mut all = kept.all(PAGE, Ctx(0), None);
        let fit = from_fn(|| Some(all.some(&other)).filter(|some| !some.is_empty()));
        assert_eq!(fit.map(|part| part.len()).sum::<usize>(), 77);
        assert!(
            kept.all(PageDigest(2), Ctx(0), None)
                .some(&words)
                .is_empty()
        );

        // The next start has them as one.
        assert!(kept.save() && kept.save());
        drop(kept);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let one = kept.unit(PAGE, Ctx(0), 0, &words).unwrap();
        assert!(one.entries().eq(0..80));
        assert!(kept.unit(PAGE, Ctx(0), 0, &other).is_none());
        // Those come by themselves when they are asked for, and with them only what is new.
        assert!(kept.all(PAGE, Ctx(0), None).some(&words).is_empty());
        kept.put(PAGE, Ctx(0), 90, &single(90), &words);
        let all = kept.all(PAGE, Ctx(0), Some(&one)).some(&words);
        assert!(all.iter().map(Image::unit).eq([Some(single(90))]));
    }

    /// As it is where a page was written to and its digest is from before.
    #[test]
    fn units_of_one_digest_made_from_other_words_are_all_kept_up_to_a_few() {
        let mut disk = Disk::default();
        let with = |n: u32| {
            let mut words = WORDS;
            words[5] += n;
            words
        };
        for run in 0..3 {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            for n in 0..8 {
                let (words, few) = (with(n), n < FOR_A_WORD as u32);
                let found = kept.get(PAGE, Ctx(0), 3, &words);
                assert_eq!(found.is_some(), run > 0 && few, "{n} in run {run}");
                if found.is_none() {
                    kept.put(PAGE, Ctx(0), 3, &full(i64::from(n) * -4), &words);
                }
                let found = kept.get(PAGE, Ctx(0), 9, &words);
                assert_eq!(found, few.then(|| full(i64::from(n) * -4)));
            }
            let enough = 8 - FOR_A_WORD as u64;
            assert_eq!(kept.tally().why, of_these(|why| why.enough = enough));
            assert!(kept.save());
            drop(kept);
            assert_eq!(disk.added.lock().unwrap().len(), usize::from(run == 0));
            disk = disk.restarted();
        }
    }

    /// As where an access of theirs turned out to be done by hand each time.
    #[test]
    fn units_that_are_outdated_give_way_to_newer_ones_also_at_the_next_start() {
        let mut disk = Disk::default();
        // They use words 3 to 10, and are entered at 3 and 9. One has used another word too.
        let (first, mut last) = (full(0), full(4 * 20));
        last.used.push(12..13);
        for run in 0..3 {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            let find = |word| kept.get(PAGE, Ctx(0), word, &WORDS);
            if run == 0 {
                assert_eq!(find(3), None);
                kept.put(PAGE, Ctx(0), 3, &first, &WORDS);
                for word in [2, 11, 12] {
                    kept.outdate(PAGE, Ctx(0), word);
                    assert_eq!(find(3), Some(first.clone()), "not made from {word}");
                }
                for n in 1..9 {
                    kept.outdate(PAGE, Ctx(0), 4);
                    assert_eq!((find(3), find(9)), (None, None));
                    let next = if n == 8 { last.clone() } else { full(n * 4) };
                    kept.put(PAGE, Ctx(0), 3, &next, &WORDS);
                    assert_eq!(find(9), Some(next));
                }
            }
            assert_eq!(find(3), Some(last.clone()), "in run {run}");
            kept.put(PAGE, Ctx(0), 3, &last, &WORDS);
            assert!(kept.save());
            drop(kept);
            assert_eq!(disk.added.lock().unwrap().len(), usize::from(run == 0));
            disk = disk.restarted();
        }
        // What an earlier start has made is outdated as well.
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        kept.outdate(PAGE, Ctx(0), 4);
        assert_eq!(kept.get(PAGE, Ctx(0), 3, &WORDS), None);
    }

    #[test]
    fn rows_without_room_in_memory_are_read_again_and_no_new_one_is_missed() {
        const PAGES: u64 = 400;
        let mut unit = full(0);
        unit.code.resize(ALIGN / 2, 0x90);
        let read = [0, AT_HAND].map(|table| {
            let disk = Disk::default();
            let room = Room {
                at_hand: 16 * ALIGN,
                table,
                ..few_rows(20)
            };
            let kept = Kept::open(&disk, IDENTITY, room);
            let has = |page| kept.get(PageDigest(page), Ctx(0), 3, &WORDS).is_some();
            for page in 0..PAGES {
                kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
                kept.rest(page, 1);
                for page in [page, page / 2, page / 3] {
                    assert!(has(page), "{page} with room for {table}");
                }
            }
            while !kept.save() {}
            while kept.merge() || kept.new.lock().merges {}
            for page in 0..PAGES {
                assert!(has(page), "{page} behind them, with room for {table}");
            }
            let (read, bytes) = kept.tally().table;
            let is_right = bytes <= table as u64 && (bytes == 0) == (table == 0);
            assert!(is_right, "{bytes} of {table}, {read} read");
            read
        });
        assert!(read[1] < 64 && read[0] > 10 * read[1], "{read:?}");
    }

    /// Not one that only came along with another one.
    #[test]
    fn a_block_of_the_table_that_went_and_is_read_again_is_told() {
        let file = InMemory::new(ALIGN << 20);
        let shape = Shape::new(0, 1 << 20);
        let [none, all] = [0, usize::MAX].map(|most| Rows::new(shape, most, Waits::SPINNING));
        let look = |rows: &Rows, slot: u64| {
            let page = (PageDigest(slot.reverse_bits()), Ctx(0));
            assert!(rows.of(&file, 16, &page, 0).is_ok_and(|its| its.is_empty()));
        };
        let is_known = |slot| regret::needed(Bound::Table, regret::hash(&[slot])).is_known();
        for slot in [0, 1, 0, 1, 2] {
            look(&none, slot);
        }
        assert_eq!(none.counts().0, 5);
        look(&all, 0);
        look(&all, 1);
        assert_eq!(all.counts().0, 16);
        assert_eq!([0, 1, 2].map(is_known), [false, regret::ON, regret::ON]);
    }

    #[test]
    fn what_is_at_hand_is_bounded_and_what_is_asked_for_again_stays() {
        let bounded = |kept: &Kept<'_>| {
            let new = kept.new.lock();
            let bytes = |half: &Half<OfPage>| -> usize {
                let places = half.values().filter_map(|its| its.places.first());
                places.map(|place| place.unit.record().len()).sum()
            };
            let [lately, before] = new.at_hand.of.each_ref().map(bytes);
            let counted = new.at_hand.bytes;
            assert!(lately <= counted && counted <= AT_HAND / 2, "{lately}");
            assert!(before <= AT_HAND / 2, "{before}");
        };
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        kept.put(PAGE, Ctx(0), 3, &full(0), &WORDS);
        let mut large = full(4);
        large.code.resize(BATCH, 0x90);
        for page in 2..40 {
            kept.put(PageDigest(page), Ctx(0), 3, &large, &WORDS);
        }
        assert!(kept.save());
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        for page in 2..40 {
            assert_eq!(kept.get(PAGE, Ctx(0), 3, &WORDS), Some(full(0)));
            assert!(kept.get(PageDigest(page), Ctx(0), 3, &WORDS).is_some());
            bounded(&kept);
        }
        assert_eq!(kept.tally().pages, 39);
        // What had to go is read again, and what comes back from the half before counts as well.
        for page in (2..40).chain(30..40).chain(28..38) {
            assert!(kept.get(PageDigest(page), Ctx(0), 3, &WORDS).is_some());
            bounded(&kept);
        }
        assert!(kept.tally().pages >= 39 + 38);
    }

    #[test]
    fn a_unit_is_read_without_those_that_other_starts_made_of_its_page() {
        let mut disk = Disk::default();
        let single = |word| {
            let mut unit = full(0);
            unit.entries.truncate(1);
            unit.entries[0].word = word;
            unit
        };
        for word in 3..11 {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            kept.put(PAGE, Ctx(0), word, &single(word), &WORDS);
            while !kept.save() {}
            drop(kept);
            disk = disk.restarted();
        }
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let finds = |word| {
            let before = disk.reads.load(Ordering::Relaxed);
            let found = kept.get(PAGE, Ctx(0), word, &WORDS);
            (found, disk.reads.load(Ordering::Relaxed) - before)
        };
        for (word, reads) in [(5, 1), (5, 0), (10, 1), (3, 1), (5, 0)] {
            assert_eq!(finds(word), (Some(single(word)), reads), "{word}");
        }
        // Whoever makes a unit hears of them all.
        let mut known = Words::NONE;
        kept.known(PAGE, Ctx(0), &mut known);
        assert!((0..16).all(|word| known.has(word) == (3..11).contains(&word)));
        assert_eq!(finds(7), (Some(single(7)), 0));
        drop(kept);
        // What was outdated before it was read stays so.
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        assert!(kept.get(PAGE, Ctx(0), 5, &WORDS).is_some());
        kept.outdate(PAGE, Ctx(0), 4);
        assert!((3..11).all(|word| kept.get(PAGE, Ctx(0), word, &WORDS).is_none()));
    }

    /// The words of `PAGE` that whoever makes a unit hears of.
    fn known_of(kept: &Kept<'_>) -> Vec<u32> {
        let mut known = Words::NONE;
        kept.known(PAGE, Ctx(0), &mut known);
        (0..4096).filter(|word| known.has(*word)).collect()
    }

    fn entered_at(word: u32) -> Unit {
        let mut unit = full(0);
        unit.entries.truncate(1);
        unit.entries[0].word = word;
        unit
    }

    #[test]
    fn whoever_makes_more_units_of_a_page_reads_the_others_once() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        for word in [3, 4] {
            kept.put(PAGE, Ctx(0), word, &entered_at(word), &WORDS);
        }
        while !kept.save() {}
        drop(kept);
        let disk = disk.restarted();
        let room = Room {
            at_hand: 64 * ALIGN,
            ..ROOM
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        assert_eq!(known_of(&kept), [3, 4]);
        let mut large = full(4);
        large.code.resize(2 * ALIGN, 0x90);
        let mut others = 2..;
        for word in 5..10 {
            for page in others.by_ref().take(40) {
                kept.put(PageDigest(page), Ctx(0), 3, &large, &WORDS);
            }
            while !kept.save() {}
            // Nothing of it is at hand.
            let its = |half: &Half<OfPage>| half.contains_key(&(PAGE, Ctx(0)));
            assert!(!kept.new.lock().at_hand.of.iter().any(its));
            let before = disk.reads.load(Ordering::Relaxed);
            assert_eq!(kept.get(PAGE, Ctx(0), word, &WORDS), None);
            assert_eq!(known_of(&kept), (3..word).collect::<Vec<_>>());
            kept.put(PAGE, Ctx(0), word, &entered_at(word), &WORDS);
            assert_eq!(disk.reads.load(Ordering::Relaxed), before);
        }
        for word in 3..10 {
            assert!(kept.get(PAGE, Ctx(0), word, &WORDS).is_some());
        }
        // So is one that was made with more care.
        let careful = Image::new(&entered_at(10), &WORDS).unwrap();
        kept.add_optimized(PAGE, Ctx(0), &careful);
        assert_eq!(kept.get(PAGE, Ctx(0), 10, &WORDS), Some(entered_at(10)));
        // Whose units are outdated is no entry any more.
        kept.outdate(PAGE, Ctx(0), 4);
        assert_eq!(known_of(&kept), []);
        assert_eq!((kept.tally().lost, kept.tally().again), (0, Some(0)));
    }

    #[test]
    fn units_that_are_late_or_had_no_memory_are_not_taken_for_none() {
        // With where they are in memory, and in the file's table, which is late as well.
        for room in [ROOM, few_rows(5)] {
            let disk = Disk::default();
            let kept = Kept::open(&disk, IDENTITY, room);
            for page in 1..60 {
                kept.put(PageDigest(page), Ctx(0), 3, &entered_at(3), &WORDS);
                while !kept.save() {}
            }
            rest_long(&kept);
            drop(kept);
            for is_slow in [true, false] {
                let disk = Disk {
                    file: disk.file.copy(),
                    ..Disk::new(0)
                };
                let kept = Kept::open(&disk, IDENTITY, room);
                disk.is_slow.store(is_slow, Ordering::Relaxed);
                let memory = if is_slow { usize::MAX } else { 0 };
                disk.memory.store(memory, Ordering::Relaxed);
                assert_eq!(known_of(&kept), []);
                disk.memory.store(usize::MAX, Ordering::Relaxed);
                assert!((0..4).any(|_| kept.get(PAGE, Ctx(0), 3, &WORDS).is_some()));
                assert_eq!(known_of(&kept), [3]);
            }
        }
    }

    #[test]
    fn units_of_a_page_with_more_than_may_be_at_hand_are_not_taken_for_none() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        for word in 3..11 {
            let mut unit = entered_at(word);
            unit.code.resize(8 * ALIGN, 0x90);
            kept.put(PAGE, Ctx(0), word, &unit, &WORDS);
            assert!(kept.save());
        }
        drop(kept);
        let disk = disk.restarted();
        let room = Room {
            at_hand: 128 * ALIGN,
            ..ROOM
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        known_of(&kept);
        assert!(kept.get(PAGE, Ctx(0), 10, &WORDS).is_some());
        known_of(&kept);
        assert!(kept.new.lock().entries.of.iter().all(Half::is_empty));
    }

    /// Their batch leaves the file between the look at where they are and the one at them, and they go there once more.
    #[test]
    fn units_that_move_in_the_file_while_it_is_read_are_not_taken_for_none() {
        let disk = Disk::new(16 * BATCH);
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        kept.put(PAGE, Ctx(0), 3, &entered_at(3), &WORDS);
        while !kept.save() {}
        drop(kept);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let end = kept.new.lock().ring.end();
        let mut other = full(0);
        other.code.resize(PIECE / 2, 0x90);
        std::thread::scope(|scope| {
            let reads = scope.spawn(|| {
                *disk.stops.lock().unwrap() = Some(std::thread::current().id());
                known_of(&kept)
            });
            disk.gate.wait();
            for page in 1000..1600 {
                kept.put(PageDigest(page), Ctx(0), 3, &other, &WORDS);
                kept.rest(page, 5);
            }
            assert!(kept.new.lock().ring.first() >= end);
            disk.gate.wait();
            assert_eq!(reads.join().unwrap(), []);
        });
        assert!(disk.stops.lock().unwrap().is_none());
        while kept
            .new
            .lock()
            .at_hand
            .of
            .iter()
            .any(|half| half.contains_key(&(PAGE, Ctx(0))))
        {
            // Until the page is looked for in the file again.
            kept.new.lock().at_hand.clear(&mut Vec::new());
        }
        assert_eq!(kept.get(PAGE, Ctx(0), 3, &WORDS), Some(entered_at(3)));
        assert_eq!(known_of(&kept), [3]);
    }

    #[test]
    fn whoever_finds_no_unit_hears_where_its_page_is_entered() {
        let ask = |kept: &Kept<'_>, word, words: &[u32]| {
            let mut known = Words::NONE;
            let found = kept.unit_or_known(PAGE, Ctx(0), word, words, &mut known);
            let known: Vec<u32> = (0..16).filter(|word| known.has(*word)).collect();
            (found.is_some(), known)
        };
        let mut disk = Disk::default();
        for word in 3..6 {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            // Those of earlier starts are still in the file alone, but for one.
            assert_eq!(ask(&kept, word, &WORDS), (false, (3..word).collect()));
            kept.put(PAGE, Ctx(0), word, &entered_at(word), &WORDS);
            assert_eq!(ask(&kept, 9, &WORDS), (false, (3..=word).collect()));
            assert_eq!(ask(&kept, word, &WORDS), (true, vec![]));
            // There is one, but for other words.
            let mut others = WORDS;
            others[word as usize] ^= 1;
            assert_eq!(ask(&kept, word, &others), (false, (3..=word).collect()));
            while !kept.save() {}
            drop(kept);
            disk = disk.restarted();
        }
    }

    /// However many units a page has, they stay within their room, and the file doesn't grow at each start.
    #[test]
    fn a_page_with_more_units_than_may_be_at_hand_has_those_that_were_asked_for_last() {
        // Four units of 32 KiB in a half, as each takes a block of 64.
        let room = Room {
            at_hand: 128 * ALIGN,
            ..ROOM
        };
        let (mut disk, mut size) = (Disk::default(), None);
        // Each in a record of its own, or all in one, which is too large then.
        for (alone, start) in [true, false]
            .into_iter()
            .flat_map(|alone| (0..4).map(move |n| (alone, n)))
        {
            if start == 0 {
                (disk, size) = (Disk::default(), None);
            }
            let mut found = Vec::new();
            let kept = Kept::open(&disk, IDENTITY, room);
            for word in 3..11 {
                let mut unit = full(0);
                unit.entries.truncate(1);
                unit.entries[0].word = word;
                unit.code.resize(8 * ALIGN, 0x90);
                let had = kept.get(PAGE, Ctx(0), word, &WORDS);
                if had.is_some() {
                    found.push(word);
                } else {
                    kept.put(PAGE, Ctx(0), word, &unit, &WORDS);
                }
                assert!(!alone || kept.save());
                let new = kept.new.lock();
                for half in &new.at_hand.of {
                    let taken: usize = half.values().filter_map(List::size).sum();
                    assert!(taken <= room.at_hand / 2 + 17 * ALIGN, "{taken}");
                }
            }
            assert!(kept.save());
            let why = kept.tally().why;
            disk = disk.restarted();
            // The file got no more once it had four, which are all found again. The one record is never at hand.
            assert_eq!(found.len(), if alone && start > 0 { 4 } else { 0 });
            let partly = match (alone, start) {
                (true, _) => 4,
                (false, 0) => 0,
                (false, _) => 8,
            };
            assert_eq!(why, of_these(|why| why.partly = partly));
            let written = disk.file.written();
            assert_eq!(*size.get_or_insert(written), written);
        }
    }

    #[test]
    fn the_tally_tells_what_was_made_again_and_what_was_lost() {
        let disk = Disk::default();
        // A page has to go when two others came after it.
        let room = Room {
            at_hand: 10 * ALIGN,
            waiting: 2 * ALIGN,
            ..ROOM
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        let mut unit = full(0);
        unit.code.resize(2 * ALIGN, 0x90);
        for (page, has) in [1, 2, 3]
            .map(|page| (page, false))
            .into_iter()
            .chain([(1, true)])
        {
            let found = kept.get(PageDigest(page), Ctx(0), 3, &WORDS);
            assert_eq!(found.is_some(), has);
            // The last time as where another vCPU was as quick.
            kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
            assert!(kept.save());
        }
        disk.busy.store(true, Ordering::Relaxed);
        for page in [4, 5] {
            kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
        }
        let tally = kept.tally();
        assert_eq!((tally.found, tally.made), (1, 6));
        assert_eq!((tally.again, tally.lost), (Some(1), 1));
    }

    #[test]
    fn nothing_is_handed_over_while_the_batch_before_is_written() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        disk.busy.store(true, Ordering::Relaxed);
        let mut large = full(0);
        large.code.resize(BATCH / 2, 0x90);
        for page in 0..40 {
            kept.put(PageDigest(page), Ctx(0), 3, &large, &WORDS);
        }
        assert!(!kept.save());
        assert!(kept.new.lock().batch.size() < WAITING + BATCH);
        disk.busy.store(false, Ordering::Relaxed);
        while !kept.save() {}
        // In parts, none of which needs much memory at once.
        for part in &*disk.added.lock().unwrap() {
            assert!(part.len() < 2 * BATCH && part.len().is_multiple_of(ALIGN));
        }
        // What was at hand still is there as well.
        assert!(units_of(&disk.restarted()) > WAITING / (BATCH / 2));
    }

    #[test]
    fn a_unit_made_with_more_care_is_found_before_others_until_its_words_change() {
        let mut disk = Disk::default();
        let careful = Image::new(&full(8), &WORDS).unwrap();
        for run in 0..3 {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            let find = |word, words| kept.get(PAGE, Ctx(0), word, words);
            if run == 0 {
                kept.put(PAGE, Ctx(0), 3, &full(0), &WORDS);
                kept.add_optimized(PAGE, Ctx(0), &careful);
                kept.put(PAGE, Ctx(0), 3, &full(4), &WORDS);
            }
            for word in [3, 9] {
                assert_eq!(find(word, &WORDS), Some(full(8)), "in run {run}");
            }
            assert!(kept.save() && kept.save());
            if run == 2 {
                kept.outdate(PAGE, Ctx(0), 4);
                assert_eq!(find(3, &WORDS), None);
            }
            drop(kept);
            assert_eq!(disk.added.lock().unwrap().len(), usize::from(run == 0));
            disk = disk.restarted();
        }
    }

    #[test]
    fn a_unit_of_several_pages_is_found_by_the_last_of_them_and_by_nothing_else() {
        const OTHER: PageDigest = PageDigest(2);
        const THIRD: PageDigest = PageDigest(3);
        let mut disk = Disk::default();
        let made = |target| Image::new(&full(target), &WORDS).unwrap();
        let there = |kept: &Kept<'_>, page| -> Vec<_> {
            let all = kept.regions(page, Ctx(0));
            let target = |unit: &Image| unit.unit().unwrap().exits[0].target;
            all.iter()
                .map(|(pages, unit)| (pages.to_vec(), target(unit)))
                .collect()
        };
        let pages = [
            (0, PAGE),
            (-0x4000, OTHER),
            (1 << 40, THIRD),
            (0x8000, OTHER),
        ];
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        kept.add_region(Ctx(0), &pages, &made(4));
        kept.add_region(Ctx(0), &pages[..2], &made(8));
        kept.add_region(Ctx(0), &[], &made(4));
        kept.add_region(Ctx(0), &[(0, PAGE); REGION_PAGES + 1], &made(4));
        let last = |target| Vec::from([(pages[..2].to_vec(), target)]);
        assert_eq!(there(&kept, PAGE), last(8));
        assert_eq!(there(&kept, OTHER), last(8));
        assert!(kept.save());
        drop(kept);
        disk = disk.restarted();
        for run in 1..4 {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            // It isn't known yet that there is one, and this page has it once its first one comes.
            assert_eq!(there(&kept, OTHER), []);
            assert!(kept.get(PAGE, Ctx(0), 3, &WORDS).is_none());
            assert!(kept.units(PAGE, Ctx(0)).list.is_empty());
            kept.outdate(PAGE, Ctx(0), 3);
            for page in [OTHER, PAGE] {
                assert_eq!(
                    there(&kept, page),
                    last(4 + 4 * run),
                    "{page:?} in run {run}"
                );
            }
            assert_eq!(
                kept.regions(PAGE, Ctx(1)).len() + kept.regions(THIRD, Ctx(0)).len(),
                0
            );
            kept.add_region(Ctx(0), &pages[..2], &made(8 + 4 * run));
            assert_eq!(there(&kept, OTHER), last(8 + 4 * run));
            assert!(kept.save());
            drop(kept);
            disk = disk.restarted();
        }
    }

    #[test]
    fn units_that_a_page_has_from_now_on_stand_for_all_quick_ones_before() {
        let mut disk = Disk::default();
        let made = |words: &[u32], target| {
            let mut unit = full(target);
            let entry = |&word| EntryPoint { word, host: 0 };
            unit.entries = words.iter().map(entry).collect();
            Image::new(&unit, &WORDS).unwrap()
        };
        let targets = |kept: &Kept<'_>, word| {
            let unit = kept.get(PAGE, Ctx(0), word, &WORDS)?;
            Some(
                unit.exits
                    .iter()
                    .map(|exit| exit.target)
                    .collect::<Vec<_>>(),
            )
        };
        // What a program left there, and with more care than it.
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        for word in [3, 4, 5] {
            kept.add(PAGE, Ctx(0), word, &made(&[word], 0));
        }
        kept.add_optimized(PAGE, Ctx(0), &made(&[6], 40));
        assert!(kept.save() && kept.save());
        drop(kept);
        disk = disk.restarted();
        for run in 1..4 {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            if run == 1 {
                kept.add(PAGE, Ctx(0), 7, &made(&[7], 0));
                let before = kept.units(PAGE, Ctx(0));
                let entries = before
                    .list
                    .iter()
                    .flat_map(|unit| unit.unit().unwrap().entries);
                let mut words: Vec<u32> = entries.map(|entry| entry.word).collect();
                words.sort_unstable();
                assert_eq!(words, [3, 4, 5, 7]);
                // Another vCPU needs one more, and one that is there already.
                kept.add(PAGE, Ctx(0), 8, &made(&[8], 4));
                kept.add(PAGE, Ctx(0), 3, &made(&[3], 0));
                assert_eq!(known_of(&kept), [3, 4, 5, 6, 7, 8]);
                assert!(kept.renew(PAGE, Ctx(0), &before, &[made(&[3, 4], 8)]));
                assert_eq!(known_of(&kept), [3, 4, 6, 8]);
            }
            // At hand, on their way, and in the file.
            for stage in 0..3 {
                for word in [3, 4] {
                    let targets = targets(&kept, word).unwrap();
                    assert!(targets.contains(&8) && !targets.contains(&0));
                }
                for word in [5, 7] {
                    assert_eq!(targets(&kept, word), None, "{word} in run {run}, {stage}");
                }
                assert!(targets(&kept, 8).unwrap().contains(&4));
                assert_eq!(targets(&kept, 6), Some(vec![40]));
                if stage == 1 {
                    assert!(kept.save() && kept.save());
                }
                disk.no_room.store(true, Ordering::Relaxed);
                assert!(!kept.has_room());
                disk.no_room.store(false, Ordering::Relaxed);
            }
            drop(kept);
            assert_eq!(disk.added.lock().unwrap().len(), usize::from(run == 1));
            disk = disk.restarted();
        }
        // No room for them: nothing changes.
        let room = Room {
            waiting: ALIGN,
            ..ROOM
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        kept.add(PAGE, Ctx(0), 9, &made(&[9], 0));
        let before = kept.units(PAGE, Ctx(0));
        assert!(!kept.renew(PAGE, Ctx(0), &before, &[]));
        for word in [3, 4, 8, 9] {
            assert!(targets(&kept, word).is_some());
        }
    }

    /// Whoever makes them anew goes by the places that the old ones are entered at. For a page that has none there is nothing to do, and
    /// that is not so where they only come from a slow disk.
    #[test]
    fn units_of_a_page_that_are_late_are_not_none() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        kept.put(PAGE, Ctx(0), 3, &full(0), &WORDS);
        while !kept.save() {}
        drop(kept);
        let disk = disk.restarted();
        disk.is_slow.store(true, Ordering::Relaxed);
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let first = kept.units(PAGE, Ctx(0));
        assert!(first.list.is_empty() && !first.are_all);
        let is_there = |_: &u32| kept.units(PAGE, Ctx(0)).are_all;
        assert!((0..10).any(|time| is_there(&time)), "it never comes");
        assert_eq!(kept.units(PAGE, Ctx(0)).list.len(), 1);
        let none = |_| kept.units(PageDigest(77), Ctx(0));
        let none = (0..10).map(none).find(|units| units.are_all).unwrap();
        assert!(none.list.is_empty());
    }

    #[test]
    fn a_unit_made_with_more_care_from_words_that_changed_leaves_its_place_to_others() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let mut changed = WORDS;
        changed[4] ^= 1;
        kept.add_optimized(PAGE, Ctx(0), &Image::new(&full(8), &WORDS).unwrap());
        assert_eq!(kept.get(PAGE, Ctx(0), 3, &WORDS), Some(full(8)));
        assert_eq!(kept.get(PAGE, Ctx(0), 3, &changed), None);
        kept.put(PAGE, Ctx(0), 3, &full(0), &changed);
        assert_eq!(kept.get(PAGE, Ctx(0), 3, &changed), Some(full(0)));
        // The next one takes the place of the last.
        for target in [12, 16] {
            kept.add_optimized(PAGE, Ctx(0), &Image::new(&full(target), &changed).unwrap());
            assert_eq!(kept.get(PAGE, Ctx(0), 3, &changed), Some(full(target)));
        }
    }

    /// As many as macOS has units of once somebody is logged in, half of them with something known.
    #[test]
    fn who_asks_what_is_known_of_all_pages_again_and_again_reads_it_once() {
        const PAGES: u64 = 60_000;
        const ALL: Room = Room::of(256 << 20);
        let page = |number: u64| PageDigest::of(&[number as u32]);
        let disk = Disk::new(64 << 20);
        let kept = Kept::open(&disk, IDENTITY, ALL);
        let known = Profile::new(&[1; 100]).unwrap();
        for number in (0..PAGES).step_by(2) {
            kept.profiled(page(number), Ctx(0), &known);
            if number % 1_000 == 0 {
                assert!(kept.save());
            }
        }
        while !kept.save() {}
        drop(kept);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ALL);
        let round = || {
            let before = disk.reads.load(Ordering::Relaxed);
            let its = (0..PAGES).filter_map(|number| kept.profile(page(number), Ctx(0)));
            assert_eq!(its.count() as u64, PAGES / 2);
            disk.reads.load(Ordering::Relaxed) - before
        };
        assert!(round() as u64 >= PAGES / 2);
        assert_eq!([round(), round()], [0, 0]);
    }

    #[test]
    fn what_is_known_of_a_page_is_there_for_the_next_monitor_and_the_last_counts() {
        const OTHER: PageDigest = PageDigest(2);
        let profile = |byte: u8, len| Profile::new(&vec![byte; len]).unwrap();
        assert_eq!(Profile::new(&[0; Profile::MOST + 1]), None);
        let mut disk = Disk::default();
        let mut size = 0;
        for run in 0..4_u64 {
            // Units of another translator are of no use.
            let identity = Identity {
                units: run,
                ..IDENTITY
            };
            let kept = Kept::open(&disk, identity, ROOM);
            let known = |page, ctx| kept.profile(page, ctx);
            let last = (run > 0).then(|| profile(run as u8, 512 - run as usize + 1));
            assert_eq!(known(PAGE, Ctx(0)), last, "in run {run}");
            assert_eq!(known(PAGE, Ctx::EL1), None);
            assert_eq!(known(OTHER, Ctx(0)), None);
            assert_eq!(kept.get(PAGE, Ctx(0), 3, &WORDS), None);
            // Some come in between, and one of them is written by a vCPU at rest.
            for byte in [100, 101, run as u8 + 1] {
                let new = profile(byte, 512 - run as usize);
                kept.profiled(PAGE, Ctx(0), &new);
                assert_eq!(known(PAGE, Ctx(0)), Some(new));
                if byte == 100 {
                    let now = run + 1;
                    let wrote = (0..4)
                        .filter(|n| kept.rest(now * 1000 + n * 10, 10))
                        .count();
                    assert_eq!(wrote, 1);
                }
            }
            kept.put(PAGE, Ctx(0), 3, &full(0), &WORDS);
            assert!(kept.save() && kept.save());
            drop(kept);
            // Two with what is known, and one with a unit.
            assert_eq!(disk.added.lock().unwrap().len(), 3);
            disk = disk.restarted();
            size = disk.file.written();
        }
        let Opened { store, ring, .. } = Store::open(&disk, &wanted(&IDENTITY), usize::MAX);
        let its = store.salted((PAGE, Ctx(0)));
        let records = records(&disk);
        let counts = its.map(|page| records.iter().filter(|its| its.key() == page).count());
        assert_eq!(counts, [1, 2 * 4], "{size}");
        assert_eq!(ring.start(), 5);
    }

    #[test]
    fn what_is_known_of_a_page_and_has_no_room_on_its_way_to_the_file_is_counted() {
        const PAGES: u64 = 40;
        let disk = Disk::default();
        let room = Room {
            waiting: 8 * ALIGN,
            ..ROOM
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        let known = Profile::new(&[1; 512]).unwrap();
        for page in 0..PAGES {
            kept.profiled(PageDigest(page), Ctx(0), &known);
        }
        let unnoted = kept.tally().unnoted;
        assert!(unnoted > 0 && unnoted < PAGES, "{unnoted}");
        while !kept.save() {}
        drop(kept);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let has = |page: &u64| kept.profile(PageDigest(*page), Ctx(0)).is_some();
        assert_eq!((0..PAGES).filter(has).count() as u64, PAGES - unnoted);
    }

    /// The program waits for as long as that takes.
    #[test]
    fn a_vcpu_with_work_hands_over_and_frees_a_little_at_a_time() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let mut unit = full(0);
        unit.code.resize(PIECE / 4, 0x90);
        // What a page has is at hand once it was asked for.
        let make = |page| {
            let page = PageDigest(page);
            assert!(kept.get(page, Ctx(0), 3, &WORDS).is_none());
            kept.put(page, Ctx(0), 3, &unit, &WORDS);
        };
        let left = || {
            let lists = kept.going.lists.lock();
            lists.iter().map(BTreeMap::len).sum::<usize>()
        };
        let (mut before, mut most) = (0, 0);
        for page in 0..2_000 {
            make(page);
            let now = left();
            // The two calls each free some, and a read in between.
            assert!(now + 4 * FREED >= before, "{before} {now}");
            (before, most) = (now, most.max(now));
        }
        // A half has more than are freed at once.
        assert!(most > 16 * FREED, "{most}");
        for part in &*disk.added.lock().unwrap() {
            assert!(part.len() <= 2 * PIECE, "{}", part.len());
        }
        while left() > 0 {
            assert!(kept.rest(0, 1));
        }

        // Where memory is short all goes at once.
        for page in 2_000..4_000 {
            make(page);
            if left() > 0 {
                break;
            }
        }
        assert!(left() > 0);
        disk.no_room.store(true, Ordering::Relaxed);
        assert!(!kept.has_room());
        assert_eq!(left(), 0);
    }

    /// Four vCPUs, each in another page with a unit at every word: with room for all of them, for one or two, and for less than one. And with
    /// room where memory is short, so that all have to go again and again.
    #[test]
    fn no_page_is_read_again_for_each_of_its_units() {
        const OF_PAGE: u32 = 1024;
        const PAGES: u64 = 4;
        for (at_hand, most) in [
            (16 << 20, u64::MAX),
            (6 << 20, u64::MAX),
            (2 << 20, u64::MAX),
            (16 << 20, 4 << 20),
            (16 << 20, 1 << 20),
        ] {
            let disk = Disk::default();
            let kept = Kept::open(&disk, IDENTITY, Room { at_hand, ..ROOM });
            let words: Vec<u32> = (0..OF_PAGE).collect();
            // The units of all pages once, by turns. Returns how many had to be made, and how often the file was read.
            let round = || {
                let (made, reads) = (kept.tally().made, disk.reads.load(Ordering::Relaxed));
                let look = || {
                    let is_short = kept.tally().at_hand > most;
                    disk.no_room.store(is_short, Ordering::Relaxed);
                };
                for at in 0..u64::from(OF_PAGE) * PAGES {
                    let (page, word) = (PageDigest(at % PAGES), (at / PAGES) as u32);
                    look();
                    if !kept.has_room() {
                        look();
                    }
                    if kept.get(page, Ctx(0), word, &words).is_none() {
                        let unit = Unit {
                            code: vec![0x90; 1 << 10],
                            entries: vec![EntryPoint { word, host: 0 }],
                            used: once(word..word + 1).collect(),
                            ..Unit::default()
                        };
                        kept.put(page, Ctx(0), word, &unit, &words);
                    }
                }
                let reads = disk.reads.load(Ordering::Relaxed) - reads;
                (kept.tally().made - made, reads)
            };
            let rounds = [round(), round(), round()];
            let is_read = kept.tally().unread == 0;
            // A read is of half a MiB, and worth 32 units.
            assert!(
                rounds.iter().all(|(_, reads)| *reads < 4096 / 16),
                "{rounds:?}"
            );
            if most == u64::MAX && at_hand == 16 << 20 {
                assert_eq!((&rounds[1..], is_read), (&[(0, 0); 2][..], true));
            }
        }
    }

    #[test]
    fn a_page_that_gets_units_all_the_time_is_in_the_file_as_few_records() {
        const ROUNDS: u64 = 200;
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let words: Vec<u32> = (0..ROUNDS as u32).collect();
        for round in 0..ROUNDS as u32 {
            let unit = Unit {
                code: vec![0x90],
                entries: vec![EntryPoint {
                    word: round,
                    host: 0,
                }],
                used: once(round..round + 1).collect(),
                ..Unit::default()
            };
            kept.put(PageDigest(0), Ctx(0), round, &unit, &words);
            let mut other = full(0);
            other.code.resize(BATCH / 10, 0x90);
            let page = PageDigest(1 + u64::from(round));
            kept.put(page, Ctx(0), 3, &other, &WORDS);
        }
        while !kept.save() {}
        let disk = disk.restarted();
        assert!(disk.file.written() > 15 * BATCH);
        assert_eq!(units(&disk, PageDigest(0), Ctx(0)).len(), 1);
    }

    /// Without one, a machine that is ended without a word loses all that waits.
    #[test]
    fn a_vcpu_that_rests_has_the_pages_leave_that_got_nothing_for_long() {
        const AGE: u64 = 100;
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let put = |page| kept.put(PageDigest(page), Ctx(0), 3, &full(0), &WORDS);
        (0..20).for_each(put);
        assert!(!kept.rest(AGE - 1, AGE));
        // How old they are is only known from here on.
        assert!(!kept.rest(AGE, AGE));
        put(20);
        assert!(!kept.rest(2 * AGE - 1, AGE));
        assert!(kept.rest(2 * AGE, AGE) && !kept.rest(2 * AGE, AGE));
        assert_eq!(kept.new.lock().batch.pages_with.len(), 1);
        assert!(kept.rest(3 * AGE, AGE) && !kept.rest(9 * AGE, AGE));
        assert_eq!(units_of(&disk.restarted()), 21);

        // No more than a piece at once, and nothing while the one before is written.
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let mut large = full(0);
        large.code.resize(PIECE / 2, 0x90);
        for page in 0..7 {
            kept.put(PageDigest(page), Ctx(0), 3, &large, &WORDS);
        }
        assert!(!kept.rest(AGE, AGE));
        disk.busy.store(true, Ordering::Relaxed);
        assert!(!kept.rest(2 * AGE, AGE));
        disk.busy.store(false, Ordering::Relaxed);
        assert_eq!((0..9).filter(|_| kept.rest(2 * AGE, AGE)).count(), 4);
        assert_eq!(units_of(&disk.restarted()), 7);
    }

    /// Its timer is not to wait until the host has read a page for whoever has the lock.
    #[test]
    fn a_vcpu_that_rests_leaves_it_to_others_where_the_lock_stands_still() {
        const AGE: u64 = 100;
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        kept.put(PageDigest(0), Ctx(0), 3, &full(0), &WORDS);
        assert!(!kept.rest(AGE, AGE));
        let held = kept.new.lock();
        assert!(!kept.rest(2 * AGE, AGE));
        // So those with work read what the file needs, too.
        assert!(!kept.rested.load(Ordering::Relaxed));
        drop(held);
        assert!(kept.rest(2 * AGE, AGE));
        assert!(kept.rested.load(Ordering::Relaxed));
        assert_eq!(units_of(&disk.restarted()), 1);
    }

    /// One that only spins never empties its TLB for a holder that needs addresses, and both stand for ever.
    #[test]
    fn who_waits_for_the_store_waits_as_the_monitor_does() {
        static PAUSES: AtomicU64 = AtomicU64::new(0);
        std::thread_local! {
            static NAME: std::cell::Cell<u32> = const { std::cell::Cell::new(7) };
        }
        const WAITS: Waits = Waits {
            name: || NAME.get(),
            pause: |holder| {
                PAUSES.fetch_add(holder.into(), Ordering::Relaxed);
                std::thread::yield_now();
            },
            ..Waits::SPINNING
        };
        let disk = Disk::default();
        let kept = Kept::open_for(Begins::Anew, &disk, IDENTITY, ROOM, WAITS);
        std::thread::scope(|scope| {
            let held = kept.new.lock();
            scope.spawn(|| {
                NAME.set(8);
                kept.put(PageDigest(0), Ctx(0), 3, &full(0), &WORDS);
            });
            while PAUSES.load(Ordering::Relaxed) == 0 {
                std::thread::yield_now();
            }
            drop(held);
        });
        // By the name of who has it.
        assert_eq!(PAUSES.load(Ordering::Relaxed) % 7, 0);
    }

    /// The page does not go back to the old unit whenever it is read again, and the new one is in the file once.
    #[test]
    fn a_unit_of_the_file_that_was_outdated_and_made_anew_is_not_served_again() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        kept.put(PAGE, Ctx(0), 3, &full(0), &WORDS);
        assert!(kept.save() && kept.save());
        drop(kept);
        let disk = disk.restarted();
        let room = Room {
            at_hand: ALIGN,
            ..ROOM
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        let find = || kept.get(PAGE, Ctx(0), 3, &WORDS);
        assert_eq!(find(), Some(full(0)));
        kept.outdate(PAGE, Ctx(0), 4);
        assert_eq!(find(), None);
        kept.put(PAGE, Ctx(0), 3, &full(4), &WORDS);
        for turn in 0..3 {
            assert_eq!(find(), Some(full(4)), "in turn {turn}");
            // Others take its place at hand.
            for page in 2..20 {
                let had = kept.get(PageDigest(page), Ctx(0), 3, &WORDS);
                assert_eq!(had.is_some(), turn > 0);
                if had.is_none() {
                    kept.put(PageDigest(page), Ctx(0), 3, &full(0), &WORDS);
                }
            }
            assert!(turn == 0 || kept.save());
        }
        assert!(kept.save() && kept.save());
        drop(kept);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        assert_eq!(kept.get(PAGE, Ctx(0), 3, &WORDS), Some(full(4)));
        assert_eq!(units_of(&disk), 2 + 18);
    }

    #[test]
    fn what_is_outdated_while_it_is_on_its_way_to_the_file_does_not_come_back_but_its_successor_does()
     {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        // As if the page had to go.
        let find = || {
            kept.new.lock().at_hand.clear(&mut Vec::new());
            kept.get(PAGE, Ctx(0), 3, &WORDS)
        };
        for target in [0, 4, 8] {
            kept.put(PAGE, Ctx(0), 3, &full(target), &WORDS);
            assert_eq!(find(), Some(full(target)));
            while kept.hand_over(UNITS, 0, u64::MAX, BATCH, Who::Rests) {}
            assert!(kept.save());
            assert_eq!(find(), Some(full(target)));
            // The next batch is on its way, with another page.
            let other = PageDigest(2 + target.cast_unsigned());
            kept.put(other, Ctx(0), 3, &full(0), &WORDS);
            assert!(kept.hand_over(UNITS, 0, u64::MAX, BATCH, Who::Rests));
            assert!(kept.new.lock().leaving.is_some());
            // However long the disk takes, and however many words it is for, a page is noted once.
            (4..9).for_each(|word| kept.outdate(PAGE, Ctx(0), word));
            assert_eq!(kept.new.lock().unplaced.len(), 1);
            assert_eq!(find(), None);
        }
    }

    /// Whether they wait, are on their way or are in the file.
    #[test]
    fn nothing_that_was_made_is_made_again_because_it_had_no_room_at_hand() {
        const PAGES: u64 = 600;
        let disk = Disk::default();
        let room = Room {
            at_hand: 16 * ALIGN,
            waiting: 2 * BATCH,
            ..ROOM
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        let mut unit = full(0);
        unit.code.resize(ALIGN / 2, 0x90);
        let profile = |page: u64| Profile::new(&page.to_le_bytes()).unwrap();
        let has = |page: u64| {
            assert_eq!(kept.profile(PageDigest(page), Ctx(0)), Some(profile(page)));
            for word in [3, 9] {
                let found = kept.get(PageDigest(page), Ctx(0), word, &WORDS);
                assert!(found.is_some(), "{page}");
            }
        };
        for page in 0..PAGES {
            assert!(kept.get(PageDigest(page), Ctx(0), 3, &WORDS).is_none());
            kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
            kept.profiled(PageDigest(page), Ctx(0), &profile(page));
            // The host takes its time.
            disk.busy.store(page % 100 > 50, Ordering::Relaxed);
            has(page / 2);
            has(page * 7 / 8);
            kept.rest(page, 20);
        }
        disk.busy.store(false, Ordering::Relaxed);
        for _ in 0..2 {
            (0..PAGES).for_each(has);
            assert!(kept.save() && kept.save());
        }
        let tally = kept.tally();
        assert_eq!((tally.made, tally.lost, tally.again), (PAGES, 0, Some(0)));
        assert!(kept.new.lock().at_hand.gone > PAGES);
        drop(kept);
        assert_eq!(units_of(&disk.restarted()), PAGES as usize);
    }

    #[test]
    fn a_file_of_another_form_is_told_of_and_given_back() {
        let disk = InMemory::new(4 * BATCH);
        disk.hand(Vec::from([Act::Write {
            to: 0,
            bytes: vec![1; ALIGN],
        }]));
        let found = || Kept::open(&disk, IDENTITY, Room::of(1 << 26)).found();
        assert_eq!(found(), Found::AnotherForm);
        assert_eq!(found(), Found::Empty);
    }

    /// A question is answered with no and the next with yes, wherever they are asked.
    #[test]
    fn a_batch_that_is_there_between_two_looks_is_found() {
        const PAGES: u64 = 300;
        let disk = Disk::default();
        disk.is_late.store(true, Ordering::Relaxed);
        let room = Room {
            at_hand: 16 * ALIGN,
            waiting: 2 * BATCH,
            ..few_rows(20)
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        let mut unit = full(0);
        unit.code.resize(ALIGN / 2, 0x90);
        for page in 0..PAGES {
            kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
            // Each time there is a batch to hand over, whether the one before is there or not.
            kept.rest(page, 1);
        }
        while !kept.save() {}
        while kept.merge() || kept.new.lock().merges {}
        assert!(kept.new.lock().ring.wide() > 0);
        let has = |kept: &Kept<'_>, page| kept.get(PageDigest(page), Ctx(0), 3, &WORDS).is_some();
        let lost = (0..PAGES).filter(|page| !has(&kept, *page)).count();
        assert_eq!(lost, 0, "in this run");
        drop(kept);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let lost = (0..PAGES).filter(|page| !has(&kept, *page)).count();
        assert_eq!(lost, 0, "in the next");
    }

    #[test]
    fn a_batch_that_the_disk_did_not_take_is_as_if_it_had_never_been_written_and_is_counted() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let page = PageDigest;
        kept.put(page(1), Ctx(0), 3, &full(0), &WORDS);
        assert!(kept.save() && kept.save());
        disk.fails.store(true, Ordering::Relaxed);
        kept.put(page(2), Ctx(0), 3, &full(0), &WORDS);
        assert!(kept.save() && kept.save());
        kept.new.lock().settle(&disk, usize::MAX);
        disk.fails.store(false, Ordering::Relaxed);
        assert_eq!(kept.tally().dropped, 1);
        let [first, _] = kept.store.salted((page(1), Ctx(0)));
        assert!(kept.new.lock().newest.keys().eq([&first]));
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        kept.put(page(3), Ctx(0), 3, &full(0), &WORDS);
        assert!(kept.save() && kept.save());
        drop(kept);
        assert_eq!(units_of(&disk.restarted()), 1);
    }

    #[test]
    fn units_that_there_is_no_memory_to_write_wait_for_it_and_as_the_machine_ends_go_without_waiting()
     {
        const PAGES: u64 = 4;
        for comes in [true, false] {
            let disk = Disk::default();
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            for page in 0..PAGES {
                kept.put(PageDigest(page), Ctx(0), 3, &full(0), &WORDS);
            }
            let known = Profile::new(&[1; 8]).unwrap();
            kept.profiled(PageDigest(0), Ctx(0), &known);
            disk.no_room.store(true, Ordering::Relaxed);
            for _ in 0..3 {
                assert!(!kept.save());
            }
            if comes {
                disk.no_room.store(false, Ordering::Relaxed);
            } else {
                kept.wait_no_more();
            }
            assert!(kept.save() && kept.save());
            assert_eq!(kept.tally().dropped, 0);
            drop(kept);
            let disk = disk.restarted();
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            for page in 0..PAGES {
                let unit = kept.get(PageDigest(page), Ctx(0), 3, &WORDS);
                assert!(unit.is_some(), "page {page}, room comes: {comes}");
            }
            assert!(kept.profile(PageDigest(0), Ctx(0)).is_some());
        }
    }

    /// Each run uses some pages all the time and others once, and writes more than the file has room for.
    #[test]
    fn a_full_file_keeps_what_runs_use_and_what_was_dear() {
        const USED: Range<u64> = 0..40;
        const DEAR: Range<u64> = 40..60;
        let mut disk = Disk::new(16 * BATCH);
        let mut unit = full(0);
        unit.code.resize(PIECE / 2, 0x90);
        let careful = Image::new(&full(8), &WORDS).unwrap();
        let profile = Profile::new(&[7; 100]).unwrap();
        let parted = |page| [(0, PageDigest(page)), (0x4000, PageDigest(500 + page))];
        let mut others = 1000_u64..;
        for run in 0..6 {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            let get = |page: u64| kept.get(PageDigest(page), Ctx(0), 3, &WORDS);
            for page in USED {
                assert_eq!(get(page).is_some(), run > 0, "{page} in run {run}");
                if run == 0 {
                    kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
                }
            }
            if run == 0 {
                for page in DEAR {
                    kept.add_optimized(PageDigest(page), Ctx(0), &careful);
                    kept.profiled(PageDigest(page), Ctx(0), &profile);
                    kept.add_region(Ctx(0), &parted(page), &careful);
                }
            }
            for (n, page) in others.by_ref().take(300).enumerate() {
                assert!(get(page).is_none());
                kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
                kept.rest(n as u64, 5);
            }
            assert_eq!(kept.tally().lost, 0);
            while !kept.save() {}
            drop(kept);
            assert!(disk.file.written() <= 16 * BATCH);
            disk = disk.restarted();
        }
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        for page in DEAR {
            assert_eq!(kept.get(PageDigest(page), Ctx(0), 3, &WORDS), Some(full(8)));
            let known = kept.profile(PageDigest(page), Ctx(0));
            assert_eq!(known.as_ref(), Some(&profile));
            assert_eq!(kept.regions(PageDigest(500 + page), Ctx(0)).len(), 1);
        }
        // Of the others the newest are there.
        let last = others.next().unwrap();
        let mut there = (1000..last).filter(|page| {
            let its = kept.unit(PageDigest(*page), Ctx(0), 3, &WORDS);
            its.is_some()
        });
        assert!(there.next().unwrap() > last - 450);
        assert!(there.count() > 150);
    }

    /// A page is at hand with one of its units, and what the file had of it goes there once more, as the file goes round.
    #[test]
    fn the_rest_of_a_page_is_found_where_the_file_has_it_by_then() {
        let mut disk = Disk::new(16 * BATCH);
        let single = |word| {
            let mut unit = full(0);
            unit.entries.truncate(1);
            unit.entries[0].word = word;
            unit
        };
        for word in [5, 9] {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            kept.put(PAGE, Ctx(0), word, &single(word), &WORDS);
            while !kept.save() {}
            drop(kept);
            disk = disk.restarted();
        }
        let room = Room {
            at_hand: SIZE,
            ..ROOM
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        let end = kept.new.lock().ring.end();
        let get = |word| kept.get(PAGE, Ctx(0), word, &WORDS);
        assert_eq!(get(5), Some(single(5)));
        let mut other = full(0);
        other.code.resize(PIECE / 2, 0x90);
        for page in 1000..1600 {
            kept.put(PageDigest(page), Ctx(0), 3, &other, &WORDS);
            kept.rest(page, 5);
        }
        assert!(kept.new.lock().ring.first() >= end);
        assert_eq!(kept.tally().pages, 1);
        assert_eq!(get(9), Some(single(9)));
        assert_eq!(get(5), Some(single(5)));
        assert_eq!(kept.tally().pages, 2);
    }

    /// The disk is too slow for all that is made, so some of it is lost, and of what the file has only what nobody uses.
    #[test]
    fn what_runs_use_stays_in_a_full_file_though_new_units_have_no_room() {
        const USED: Range<u64> = 0..200;
        let mut disk = Disk::new(16 * BATCH);
        let mut unit = full(0);
        unit.code.resize(PIECE / 4, 0x90);
        let room = Room {
            waiting: 2 * BATCH,
            // What is at hand and had no room before goes to the file in the end. All that one run writes is to be less than the file holds.
            at_hand: 7 * BATCH,
            ..few_rows(20)
        };
        let mut others = 1000_u64..;
        for run in 0..4 {
            let kept = Kept::open(&disk, IDENTITY, room);
            for page in USED {
                let found = kept.get(PageDigest(page), Ctx(0), 3, &WORDS);
                assert_eq!(found.is_some(), run > 0, "{page} in run {run}");
                if run == 0 {
                    kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
                    kept.rest(page, 1);
                }
            }
            for (n, page) in others.by_ref().take(1200).enumerate() {
                disk.busy.store(n % 200 < 180, Ordering::Relaxed);
                kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
            }
            disk.busy.store(false, Ordering::Relaxed);
            assert!(kept.tally().lost > 100, "{}", kept.tally().lost);
            assert_eq!(kept.tally().left, 0);
            while !kept.save() {}
            drop(kept);
            disk = disk.restarted();
        }
    }

    #[test]
    fn what_runs_use_and_leaves_a_full_file_as_too_much_waits_is_counted() {
        const USED: Range<u64> = 0..40;
        let disk = Disk::new(16 * BATCH);
        let mut unit = full(0);
        unit.code.resize(PIECE / 4, 0x90);
        let known = Profile::new(&[7; 100]).unwrap();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        for page in USED {
            kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
            if page % 2 == 0 {
                kept.profiled(PageDigest(page), Ctx(0), &known);
            }
        }
        while !kept.save() {}
        let mut others = 1000..;
        while kept.new.lock().ring.has_free(SPARE) {
            let page = others.next().unwrap();
            kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
            kept.save();
        }
        while !kept.save() {}
        drop(kept);
        let disk = disk.restarted();
        let there = |kept: &Kept<'_>| {
            let has = |page: &u64| {
                let unit = kept.get(PageDigest(*page), Ctx(0), 3, &WORDS);
                [
                    unit.is_some(),
                    kept.profile(PageDigest(*page), Ctx(0)).is_some(),
                ]
            };
            USED.flat_map(|page| has(&page)).filter(|is| *is).count() as u64
        };
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        let before = there(&kept);
        assert_eq!(before, 40 + 20);
        // Nothing more has room on its way.
        kept.new.lock().most_waiting = 1;
        rest_long(&kept);
        let left = kept.tally().left;
        drop(kept);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        assert!(left > 0);
        assert_eq!(there(&kept), before - left);
    }

    #[test]
    fn a_full_file_makes_room_though_what_it_reads_for_that_is_late() {
        const USED: Range<u64> = 0..200;
        let mut disk = Disk::new(16 * BATCH);
        let mut unit = full(0);
        unit.code.resize(PIECE / 4, 0x90);
        let mut others = 1000_u64..;
        for run in 0..4 {
            let kept = Kept::open(&disk, IDENTITY, few_rows(20));
            disk.is_slow.store(true, Ordering::Relaxed);
            for page in USED {
                let find = || kept.get(PageDigest(page), Ctx(0), 3, &WORDS).is_some();
                // The table's block, and the record, which may lie in two pieces.
                let found = (0..4).any(|_| find());
                assert_eq!(found, run > 0, "{page} in run {run}");
                if run == 0 {
                    kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
                }
                kept.rest(page, 1);
            }
            // What one run uses has room, and what two do has none.
            for page in others.by_ref().take(380) {
                // Each piece leaves the memory again after a while.
                if page % 16 == 0 {
                    disk.came.lock().unwrap().clear();
                }
                kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
                let did = (0..6).filter(|_| kept.rest(page, 1)).count();
                assert!(did <= 6);
            }
            rest_long(&kept);
            assert_eq!(kept.tally().lost, 0, "in run {run}");
            while !kept.save() {}
            drop(kept);
            disk = disk.restarted();
        }
    }

    /// As a disk that takes seconds for a read just then.
    #[test]
    fn all_units_of_a_run_are_in_the_file_though_it_is_late_for_ever_as_the_machine_ends() {
        const OLD: Range<u64> = 0..300;
        const NEW: Range<u64> = 1000..1100;
        let mut unit = full(0);
        unit.code.resize(PIECE / 4, 0x90);
        // A small file is full before that, and a large one has room for all.
        for size in [16 * BATCH, SIZE] {
            let mut disk = Disk::new(size);
            for run in 0..3 {
                let kept = Kept::open(&disk, IDENTITY, few_rows(20));
                for page in OLD {
                    if kept.get(PageDigest(page), Ctx(run), 3, &WORDS).is_none() {
                        kept.put(PageDigest(page), Ctx(run), 3, &unit, &WORDS);
                    }
                    kept.rest(page, 1);
                }
                rest_long(&kept);
                while !kept.save() {}
                drop(kept);
                disk = disk.restarted();
            }

            let kept = Kept::open(&disk, IDENTITY, few_rows(20));
            disk.is_stuck.store(true, Ordering::Relaxed);
            for page in NEW {
                assert!(kept.get(PageDigest(page), Ctx(0), 3, &WORDS).is_none());
                kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
            }
            let is_saved = (0..1000).any(|_| kept.save());
            let lost = kept.tally().lost;
            std::println!(
                "{size}: {lost} of {} units are not on their way, {:?}",
                NEW.count(),
                kept.tally().why
            );
            assert!(!is_saved && lost > 0, "it needed nothing that was late");
            kept.wait_no_more();
            assert!((0..10_000).any(|_| kept.save()), "{:?}", kept.tally());
            let tally = kept.tally();
            assert_eq!(tally.lost, 0);
            drop(kept);

            let disk = disk.restarted();
            let kept = Kept::open(&disk, IDENTITY, few_rows(20));
            let there = |ctx, pages: Range<u64>| {
                let get = |page: &u64| kept.get(PageDigest(*page), Ctx(ctx), 3, &WORDS);
                pages.filter(|page| get(page).is_some()).count()
            };
            let old: usize = (0..3).map(|run| there(run, OLD)).sum();
            std::println!(
                "{old} of the old ones are there, {} times one was given up, {} blocks unseen",
                tally.left,
                tally.unseen
            );
            assert_eq!(there(0, NEW), NEW.count());
            if size == SIZE {
                assert_eq!((old, tally.left, tally.unseen), (3 * OLD.count(), 0, 0));
            } else {
                assert!(old > 0 && tally.unseen > 0, "none had to make room, or all");
            }
        }
    }

    /// While no vCPU rests and the disk takes nothing, there is room for some units only. The others follow later in the same run.
    #[test]
    fn units_that_had_no_room_go_to_the_file_once_vcpus_rest() {
        const PAGES: u64 = 250;
        let disk = Disk::default();
        let room = Room {
            waiting: 2 * BATCH,
            ..few_rows(20)
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        let mut unit = full(0);
        unit.code.resize(PIECE / 4, 0x90);
        disk.busy.store(true, Ordering::Relaxed);
        for page in 0..PAGES {
            kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
        }
        let lost = kept.tally().lost;
        assert!(lost > PAGES / 2);
        assert_eq!(kept.tally().why, of_these(|why| why.full = lost));
        disk.busy.store(false, Ordering::Relaxed);
        for now in 0..2000 {
            kept.rest(now, 5);
        }
        assert_eq!(kept.tally().lost, 0);
        drop(kept);
        assert_eq!(units_of(&disk.restarted()), PAGES as usize);
    }

    /// Nobody rests here, so whoever finds no room has to help.
    #[test]
    fn there_is_room_again_once_the_disk_takes_something() {
        let disk = Disk::default();
        let room = Room {
            waiting: 2 * BATCH,
            ..few_rows(20)
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        let mut unit = full(0);
        unit.code.resize(PIECE / 4, 0x90);
        let put = |pages: Range<u64>| {
            pages.for_each(|page| kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS));
            kept.tally().lost
        };
        disk.busy.store(true, Ordering::Relaxed);
        assert!(put(0..250) > 100);
        disk.busy.store(false, Ordering::Relaxed);
        let before = put(250..260);
        assert_eq!(put(260..500), before);
    }

    /// Its reads may take as long as those of a disk do. The file is full here, and its table gets rows all the time.
    #[test]
    fn a_vcpu_with_work_does_not_read_the_file_to_write_there() {
        let mut disk = Disk::new(16 * BATCH);
        let mut unit = full(0);
        unit.code.resize(PIECE / 4, 0x90);
        let mut wrote = 0;
        // No run goes round, or it would write its own once more.
        for run in 0..6 {
            let room = Room {
                waiting: 2 * BATCH,
                ..few_rows(200)
            };
            let kept = Kept::open(&disk, IDENTITY, room);
            for number in run * 600..(run + 1) * 600 {
                let page = PageDigest(number);
                assert!(kept.get(page, Ctx(0), 3, &WORDS).is_none());
                let (reads, added) = (
                    disk.reads.load(Ordering::Relaxed),
                    disk.added.lock().unwrap().len(),
                );
                kept.put(page, Ctx(0), 3, &unit, &WORDS);
                assert_eq!(disk.reads.load(Ordering::Relaxed), reads, "{number}");
                wrote += disk.added.lock().unwrap().len() - added;
                // Those that rest have room made, but mostly come too late to write.
                disk.busy.store(number % 16 != 0, Ordering::Relaxed);
                for n in 0..3 {
                    kept.rest(number * 3 + n, 200);
                }
                disk.busy.store(false, Ordering::Relaxed);
            }
            assert_eq!(kept.tally().lost, 0);
            while !kept.save() {}
            drop(kept);
            disk = disk.restarted();
        }
        assert!(wrote > 20, "{wrote}");
    }

    /// What the file has is found in every later run, though a start looks at the newest batches alone, and a page that it doesn't
    /// have costs no read of it.
    #[test]
    fn the_table_has_what_went_to_the_file_before() {
        const PAGES: u32 = 500;
        const ROWS: usize = 20;
        let page = |number: u32| PageDigest::of(&[number]);
        let mut disk = Disk::default();
        let mut wide = 0;
        for run in 0..4 {
            let room = Room {
                at_hand: 16 * ALIGN,
                ..few_rows(ROWS)
            };
            let kept = Kept::open(&disk, IDENTITY, room);
            assert!(kept.new.lock().rows < 2 * ROWS);
            for number in run * PAGES..(run + 1) * PAGES {
                let before = disk.reads.load(Ordering::Relaxed);
                assert!(kept.get(page(number), Ctx(0), 3, &WORDS).is_none());
                assert!(kept.profile(page(number), Ctx(0)).is_none());
                let reads = disk.reads.load(Ordering::Relaxed) - before;
                disk.vain.fetch_add(reads, Ordering::Relaxed);
                kept.put(page(number), Ctx(0), 3, &full(0), &WORDS);
                for turn in 0..4 {
                    kept.rest(u64::from(number) * 4 + turn, 5);
                    let known = number * 7 / 8 + turn as u32;
                    if known <= number {
                        let found = kept.get(page(known), Ctx(0), 3, &WORDS);
                        assert_eq!(found, Some(full(0)), "{known} at {number}");
                    }
                }
            }
            while !kept.save() {}
            let its = kept.new.lock().ring.wide();
            assert!(its >= wide.max(2), "{its} blocks are in use");
            wide = its;
            assert!(kept.new.lock().rows < 2 * ROWS);
            drop(kept);
            let vain = disk.vain.load(Ordering::Relaxed);
            assert!(vain < PAGES as usize / 20, "{vain}");
            disk = disk.restarted();
        }
        assert_eq!(units_of(&disk), 4 * PAGES as usize);
        let Opened { ring, newest, .. } = Store::open(&disk, &wanted(&IDENTITY), usize::MAX);
        let rows = ring.has().rows as usize + newest.len();
        assert_eq!(rows, records(&disk).len());
    }

    /// However much a run adds without a pause, it leaves no more rows out of the table than the next start has room for.
    #[test]
    fn a_start_finds_what_came_last_from_a_run_that_never_rested() {
        const PAGES: u64 = 12_000;
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        let unit = Image::new(&full(0), &WORDS).unwrap();
        let page = |number: u64| PageDigest(number.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        for number in 0..PAGES {
            kept.add(page(number), Ctx(0), 3, &unit);
            if number % 100 == 0 {
                kept.save();
                let new = kept.new.lock();
                assert!(new.leaves + new.rows <= kept.most_rows);
            }
        }
        while !kept.save() {}
        assert_eq!(kept.tally().lost, 0);
        drop(kept);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        let has = |number: &u64| kept.unit(page(*number), Ctx(0), 3, &WORDS).is_some();
        assert_eq!((0..PAGES).filter(has).count(), PAGES as usize);
    }

    /// What a start finds of the newest batches, in their order, how far they go, and how often it read the file for that.
    fn newest(disk: &Disk) -> (Vec<[u8; size_of::<Record>()]>, u64, usize) {
        let before = disk.reads.load(Ordering::Relaxed);
        let its = Store::open(disk, &wanted(&IDENTITY), usize::MAX);
        let reads = disk.reads.load(Ordering::Relaxed) - before;
        assert!(its.unnoted.is_none());
        let records = its.newest.iter().map(Record::bytes).collect();
        (records, its.ring.end(), reads)
    }

    #[test]
    fn a_start_reads_a_few_lists_in_place_of_each_index_and_finds_the_same() {
        let mut disk = Disk::new(24 << 20);
        let unit = Image::new(&full(0), &WORDS).unwrap();
        let page = |number: u64| PageDigest(number.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let (mut number, mut most, mut damaged) = (0, 0, 0);
        for run in 0..20_u64 {
            // Rows go to the table in some runs, and in others all wait.
            let rows = [500, 2_500, 100_000][run as usize % 3];
            let kept = Kept::open(&disk, IDENTITY, few_rows(rows));
            for _ in 0..[300, 2_000, 10, 4_000][run as usize % 4] {
                kept.add(page(number), Ctx(0), 3, &unit);
                number += 1;
                if number % 7 == 0 {
                    kept.rest(number, 40);
                }
            }
            // Some end without a word.
            let is_told = run % 5 != 4;
            while is_told && !kept.save() {}
            drop(kept);
            disk = disk.restarted();
            let (its, end, reads) = newest(&disk);
            let heads = || {
                let slots = [0, ALIGN].into_iter();
                slots.map(|at| {
                    let mut head = [0; ALIGN];
                    assert!(disk.file.read(at, &mut head));
                    (at, head)
                })
            };
            // The same without any list: a head says nothing behind its end.
            let plain = Disk::new(0);
            let plain = Disk {
                file: disk.file.copy(),
                ..plain
            };
            let without = heads().map(|(to, head)| {
                let len = ring::head_len();
                let mut bytes = vec![0; ALIGN];
                bytes[..len].copy_from_slice(&head[..len]);
                Act::Write { to, bytes }
            });
            plain.file.hand(without.collect());
            let (all, its_end, indexes) = newest(&plain);
            assert!(its == all, "run {run}: {} and {}", its.len(), all.len());
            assert_eq!(end, its_end, "run {run}");
            if is_told {
                // The heads, the first bytes, the filter, and then the lists.
                let lists = its.len() / Listing::RECORDS + 2;
                assert!(reads <= 20 + lists, "run {run}: {reads} for {}", its.len());
                most = most.max(indexes);
            }
            // One that is damaged is as good as none, and so are those before it.
            let opened = Store::open(&disk, &wanted(&IDENTITY), usize::MAX);
            if let Some(at) = opened.ring.listed()
                && opened.ring.unmerged().contains(&at)
                && let Some(list) = Listing::read(&disk, opened.ring.blocks(), at)
            {
                damaged += 1;
                let place = opened.ring.blocks().at(list.before.unwrap_or(at));
                let mut bytes = vec![0; ALIGN];
                assert!(disk.file.read(place, &mut bytes));
                bytes[Listing::FIRST + 3] ^= 1;
                let copy = Disk {
                    file: disk.file.copy(),
                    ..Disk::new(0)
                };
                copy.file.hand(vec![Act::Write { to: place, bytes }]);
                let (found, ..) = newest(&copy);
                assert!(found == all, "run {run}: a list is damaged");
            }
        }
        assert!(most > 100 && damaged > 5, "{most}, {damaged}");
    }

    /// Those of the pages that came last are there.
    #[test]
    fn a_block_of_the_table_with_too_many_rows_loses_the_oldest() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        // All in one, however many are in use.
        let page = |number: u64| PageDigest(number << 32);
        for number in 0..400 {
            kept.put(page(number), Ctx(0), 3, &full(0), &WORDS);
            kept.rest(number, 1);
        }
        while kept.rest(1000, 1) || kept.rest(2000, 1) {}
        drop(kept);
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let is_there = |number: &u64| kept.get(page(*number), Ctx(0), 3, &WORDS).is_some();
        let there: Vec<u64> = (0..400).filter(is_there).collect();
        assert!((95..135).contains(&there.len()), "{}", there.len());
        assert!(there.iter().copied().eq(400 - there.len() as u64..400));
    }

    /// The batches are there, so the next start has the table made of them.
    #[test]
    fn rows_that_the_disk_did_not_take_cost_nothing() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, few_rows(20));
        for number in 0..30 {
            kept.put(PageDigest(number), Ctx(0), 3, &full(0), &WORDS);
            assert!(kept.save());
        }
        assert!(kept.merge());
        disk.fails.store(true, Ordering::Relaxed);
        assert!(!kept.merge() || !kept.merge());
        disk.fails.store(false, Ordering::Relaxed);
        for number in 30..50 {
            kept.put(PageDigest(number), Ctx(0), 3, &full(0), &WORDS);
            assert!(kept.save());
        }
        assert!(!kept.merge(), "it tried again");
        let mut disk = disk;
        for _ in 0..2 {
            disk = disk.restarted();
            let kept = Kept::open(&disk, IDENTITY, few_rows(20));
            for number in 0..50 {
                let found = kept.get(PageDigest(number), Ctx(0), 3, &WORDS);
                assert!(found.is_some(), "{number}");
            }
            while kept.merge() {}
            assert_eq!(kept.new.lock().rows, 0);
        }
    }

    /// A disk may take half a second, and what is made of a page meanwhile isn't to look for its record each time.
    #[test]
    fn what_a_slow_disk_brings_is_not_asked_for_again_for_each_unit() {
        let page = PageDigest(1);
        let mut disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        for word in 3..11 {
            let mut unit = full(0);
            unit.entries.truncate(1);
            unit.entries[0].word = word;
            kept.put(page, Ctx(0), word, &unit, &WORDS);
        }
        while !kept.save() {}
        drop(kept);
        for comes_at in [0, 150, 5_000, 500_000] {
            disk = disk.restarted();
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            *disk.now.lock().unwrap() = Some(0);
            disk.comes_at.store(comes_at, Ordering::Relaxed);
            let step = 10;
            let found = (0..).find(|n| {
                *disk.now.lock().unwrap() = Some(n * step);
                kept.unit(page, Ctx(0), (3 + n % 8) as u32, &WORDS)
                    .is_some()
            });
            let (found, lates) = (found.unwrap() * step, disk.lates.load(Ordering::Relaxed));
            let most = comes_at + (comes_at / OF_ITS_TIME).max(AGAIN) + step;
            assert!(comes_at <= found && found <= most, "{comes_at}: {found}");
            assert!(lates <= 60, "{comes_at}: {lates} looks in vain");
            let spared = kept.tally().spared;
            assert_eq!(spared + lates as u64, found / step, "{comes_at}");
        }
    }

    /// Mostly nobody asks again: whoever wanted it has made the unit. That says nothing of the next record, nor of how long this one takes
    /// another time.
    #[test]
    fn what_was_late_long_ago_has_nothing_else_wait() {
        let page = PageDigest(1);
        let mut disk = Disk::default();
        for words in [3..7, 7..11] {
            let kept = Kept::open(&disk, IDENTITY, ROOM);
            for word in words {
                let mut unit = full(0);
                unit.entries.truncate(1);
                unit.entries[0].word = word;
                kept.put(page, Ctx(0), word, &unit, &WORDS);
            }
            while !kept.save() {}
            drop(kept);
            disk = disk.restarted();
        }
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let asks = |word, at, comes_at| {
            *disk.now.lock().unwrap() = Some(at);
            disk.comes_at.store(comes_at, Ordering::Relaxed);
            kept.unit(page, Ctx(0), word, &WORDS).is_some()
        };
        assert!(!asks(3, 0, u64::MAX));
        // Another record, at once and long after.
        assert!(asks(8, 10, 0));
        assert!(!asks(4, 1_000_000, u64::MAX));
        assert!(!asks(4, 1_000_100, 0), "asked again too early");
        assert!(asks(4, 1_000_200, 0));
    }

    /// As a crash leaves it at any moment, whatever the disk had written by then.
    #[test]
    fn a_file_that_is_cut_off_while_it_goes_round_gives_no_wrong_unit() {
        /// Has what it is handed done when it is told to.
        struct Late(InMemory, Mutex<Vec<Act>>);
        impl File for Late {
            fn size(&self) -> usize {
                self.0.size()
            }
            fn read(&self, at: usize, to: &mut [u8]) -> bool {
                self.0.read(at, to)
            }
        }
        impl Sink for Late {
            fn ready(&self) -> bool {
                true
            }
            fn hand(&self, acts: Vec<Act>) {
                let mut late = self.1.lock().unwrap();
                late.extend(acts);
                // The last ones first, and one of them never.
                while late.len() > 6 {
                    let act = late.pop();
                    let lost = late.len().is_multiple_of(5);
                    self.0.hand(act.into_iter().filter(|_| !lost).collect());
                }
            }
        }
        let disk = Late(InMemory::new(3 * BATCH), Mutex::default());
        let code = |page: u64| {
            let mut unit = full(0);
            unit.code.resize(PIECE / 3 + page as usize * 16, page as u8);
            unit
        };
        let mut found = 0;
        let mut wide = 0;
        for run in 0..8 {
            let kept = Kept::open(&disk, IDENTITY, few_rows(4));
            for page in 0..run * 30 + 30 {
                let unit = kept.get(PageDigest(page), Ctx(0), 3, &WORDS);
                assert!(
                    unit.as_ref().is_none_or(|unit| *unit == code(page)),
                    "{page}"
                );
                found += usize::from(unit.is_some());
                if unit.is_none() {
                    kept.put(PageDigest(page), Ctx(0), 3, &code(page), &WORDS);
                }
                kept.rest(page, 2);
            }
            while !kept.save() {}
            wide = kept.new.lock().ring.wide();
        }
        assert!(found > 50 && wide > 1, "{found}, {wide}");
    }

    /// Without a file nobody notes what this run has made, and a monitor that counts still says what it had to make again.
    #[test]
    fn a_unit_that_had_to_go_is_known_as_such_without_a_file() {
        let disk = Disk::default();
        let room = Room {
            at_hand: ALIGN,
            waiting: 0,
            ..ROOM
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        let make = |page: u64| {
            assert!(kept.unit(PageDigest(page), Ctx(0), 3, &WORDS).is_none());
            let unit = Image::new(&full(0), &WORDS).unwrap();
            kept.add(PageDigest(page), Ctx(0), 3, &unit).is_known()
        };
        // What had to go is counted for all tests together, and no other has these pages.
        const FIRST: u64 = 1 << 40;
        assert!(!(FIRST..FIRST + 100).any(make), "none of them was there");
        assert_eq!(make(FIRST), regret::ON);
        assert!(kept.unit(PageDigest(FIRST), Ctx(0), 3, &WORDS).is_some());
        assert_eq!(kept.tally().again, None);
    }

    #[test]
    fn a_batch_has_so_few_pages_that_its_index_is_less_than_64_kib() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let page = PageDigest;
        for n in 0..3000 {
            kept.put(page(n), Ctx(0), 3, &full(0), &WORDS);
        }
        while !kept.save() {}
        let batches = disk.added.lock().unwrap().len();
        assert!(batches >= 3000_usize.div_ceil(MOST_RECORDS));
        const { assert!(super::super::HEADER + MOST_RECORDS * super::super::INDEX_ROW < 64 << 10) };
        assert_eq!(units_of(&disk.restarted()), 3000);
    }

    #[test]
    fn units_are_at_hand_without_a_file_too() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, Room { waiting: 0, ..ROOM });
        assert_eq!(kept.get(PAGE, Ctx(0), 3, &WORDS), None);
        kept.put(PAGE, Ctx(0), 3, &full(0), &WORDS);
        assert_eq!(kept.get(PAGE, Ctx(0), 9, &WORDS), Some(full(0)));
        assert!(kept.save() && disk.added.lock().unwrap().is_empty());
    }

    #[test]
    fn without_memory_to_spare_nothing_new_is_kept_and_the_file_still_serves() {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        kept.put(PAGE, Ctx(0), 3, &full(0), &WORDS);
        assert!(kept.save());
        let disk = disk.restarted();
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        disk.no_room.store(true, Ordering::Relaxed);
        for page in 1..10 {
            let unit = kept.get(PageDigest(page), Ctx(0), 3, &WORDS);
            assert_eq!(unit, (page == 1).then(|| full(0)));
            kept.put(PageDigest(page), Ctx(0), 9, &full(4), &WORDS);
            let new = kept.new.lock();
            assert!(new.at_hand.of.iter().all(BTreeMap::is_empty) && new.batch.is_empty());
        }
        assert_eq!(kept.tally().lost, 9);
        assert_eq!(kept.tally().why, of_these(|why| why.memory = 9));
        let careful = Image::new(&full(8), &WORDS).unwrap();
        kept.add_optimized(PAGE, Ctx(0), &careful);
        kept.add_region(Ctx(0), &[(0, PAGE), (0x4000, PageDigest(2))], &careful);
        assert_eq!(kept.tally().lost, 11);
        assert_eq!(kept.tally().why, of_these(|why| why.memory = 11));
    }

    /// The rows of some pages go to other blocks then.
    #[test]
    fn a_page_is_found_by_whoever_reads_the_table_while_it_gets_more_blocks() {
        let disk = Disk::default();
        let room = few_rows(5);
        let unit = full(4);
        let kept = Kept::open(&disk, IDENTITY, room);
        let put = |kept: &Kept<'_>, pages: Range<u64>| {
            for page in pages {
                kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
                while page % 100 == 99 && kept.rest(page, 0) {}
            }
        };
        put(&kept, 0..300);
        while !kept.save() {}
        drop(kept);
        let disk = disk.restarted();
        let mut moved = 0;
        for page in 0..4 {
            let disk = Disk {
                file: disk.file.copy(),
                ..Disk::new(0)
            };
            let kept = Kept::open(&disk, IDENTITY, room);
            let before = kept.new.lock().ring.wide();
            std::thread::scope(|scope| {
                let reads = scope.spawn(|| {
                    *disk.stops.lock().unwrap() = Some(std::thread::current().id());
                    kept.get(PageDigest(page), Ctx(0), 3, &WORDS).is_some()
                });
                disk.gate.wait();
                put(&kept, 1000..3000);
                disk.gate.wait();
                assert!(reads.join().unwrap(), "{page}");
            });
            moved += u32::from(kept.new.lock().ring.wide() > before);
        }
        assert_eq!(moved, 4);
    }

    #[test]
    fn many_vcpus_lose_no_unit() {
        let disk = Disk::default();
        // They may be faster than the batches are written, so there is room for all, twice: a batch isn't always filled to its end.
        let waiting = 800 * BATCH / 50;
        let room = Room {
            at_hand: BATCH,
            waiting,
            ..few_rows(5)
        };
        let kept = Kept::open(&disk, IDENTITY, room);
        let mut unit = full(0);
        unit.code.resize(BATCH / 50, 0x90);
        std::thread::scope(|scope| {
            for cpu in 0..4 {
                let (kept, unit) = (&kept, &unit);
                scope.spawn(move || {
                    for page in 0..100 {
                        kept.put(PageDigest(page), Ctx(cpu), 3, unit, &WORDS);
                        kept.rest(page, 2);
                        let before = PageDigest(page / 2);
                        assert!(kept.get(before, Ctx(cpu), 3, &WORDS).is_some());
                    }
                });
            }
        });
        while !kept.save() {}
        assert_eq!(kept.tally().lost, 0);
        assert!(kept.new.lock().ring.wide() > 0);
        let disk = disk.restarted();
        assert!(disk.file.written() > 4 * BATCH);
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        for (cpu, page) in (0..4).flat_map(|cpu| (0..100).map(move |page| (cpu, page))) {
            let found = kept.get(PageDigest(page), Ctx(cpu), 3, &WORDS);
            assert!(found.is_some(), "page {page} of {cpu}");
        }
    }

    /// The translator of that number, on one machine.
    fn by(translator: u64) -> Identity {
        Identity {
            units: translator,
            ..IDENTITY
        }
    }

    const PAGES: Range<u64> = 0..12;

    /// Each translator's units are others: they leave for another page.
    fn unit_by(translator: u64) -> Unit {
        full(translator.cast_signed() << 14)
    }

    /// Two runs of a machine: in the second one the table has all that others left.
    fn run_by(disk: Disk, identity: Identity) -> Disk {
        run_once_by(run_once_by(disk, identity), identity)
    }

    /// It makes units of all pages, says something of one, and rests.
    fn run_once_by(disk: Disk, identity: Identity) -> Disk {
        let kept = Kept::open(&disk, identity, few_rows(4));
        for page in PAGES {
            let unit = unit_by(identity.units);
            kept.put(PageDigest(page), Ctx(0), 3, &unit, &WORDS);
            // So that they are many batches.
            if page % 4 == 0 {
                rest_long(&kept);
            }
        }
        let page = PageDigest(1000 + identity.units);
        kept.profiled(page, Ctx(0), &Profile::new(&[7; 30]).unwrap());
        rest_long(&kept);
        assert!(kept.save() && kept.save());
        disk.restarted()
    }

    /// How many pages the file has units of by this identity. It has no others.
    fn has_by(disk: &Disk, identity: Identity) -> usize {
        let kept = Kept::open(disk, identity, ROOM);
        let unit = |page: &u64| kept.get(PageDigest(*page), Ctx(0), 3, &WORDS);
        let units = PAGES.filter_map(|page| unit(&page));
        units
            .inspect(|unit| assert_eq!(*unit, unit_by(identity.units)))
            .count()
    }

    /// The first bytes of all batches with units, by whom they are.
    fn batches_by(disk: &Disk, identity: Identity) -> usize {
        let start = [&MAGIC[..], &wanted(&identity)[UNITS]].concat();
        let is_one = |at: &usize| {
            let mut first = vec![0; start.len()];
            disk.file.read(*at, &mut first) && first == start
        };
        (0..disk.size()).step_by(ALIGN).filter(is_one).count()
    }

    #[test]
    fn the_disk_gets_back_what_all_translators_made_but_the_last_two() {
        let mut disk = Disk::default();
        let all = PAGES.count();
        for last in 1..6 {
            disk = run_by(disk, by(last));
            for one in 1..=last {
                let (stays, batches) = (last - one < 2, batches_by(&disk, by(one)));
                assert_eq!(batches > 0, stays, "{one} of {last}: {batches}");
                assert_eq!(has_by(&disk, by(one)), if stays { all } else { 0 });
                // This is good for any.
                let kept = Kept::open(&disk, by(last), ROOM);
                assert!(kept.profile(PageDigest(1000 + one), Ctx(0)).is_some());
            }
        }
        // One of them once more, and then the other.
        disk = run_by(run_by(disk, by(4)), by(5));
        assert_eq!((has_by(&disk, by(4)), has_by(&disk, by(5))), (all, all));
    }

    #[test]
    fn nobody_has_the_units_of_another_translator_read_ahead() {
        // Of all that was handed over, so many bytes that are no part of the table.
        let ahead = |disk: &Disk| {
            let kept = Kept::open(disk, IDENTITY, few_rows(4));
            let units = kept.new.lock().ring.shape().end() as usize * ALIGN;
            drop(kept);
            let ranges = take(&mut *disk.ahead.lock().unwrap());
            let of_units = ranges.iter().filter(|its| its.start >= units);
            of_units.map(ExactSizeIterator::len).sum::<usize>()
        };
        let other_cpu = Identity { cpu: 5, ..IDENTITY };
        let one = |disk: Disk, identity, minutes| {
            let kept = Kept::open(&disk, identity, few_rows(4));
            for page in PAGES {
                let its = PageDigest(page + 100 * identity.units + 1000 * identity.cpu);
                kept.put(its, Ctx(0), 3, &unit_by(1), &WORDS);
            }
            for minute in 0..minutes {
                kept.rest(minute * FIRST, 1);
            }
            while !kept.save() {}
            disk.restarted()
        };
        let [mine, other] = [by(IDENTITY.units), by(IDENTITY.units + 1)];
        for (last, reads) in [(mine, true), (other, false), (other_cpu, false)] {
            let disk = one(Disk::default(), last, 0);
            assert_eq!(ahead(&disk) > 0, reads, "{last:?}");
        }
        // It ran once, but not for long enough to note what it wants: nearly all may still be the other's. Once it has, all is as ever.
        let disk = one(one(Disk::default(), other, 0), mine, 0);
        assert_eq!(ahead(&disk), 0);
        let disk = one(disk, mine, 100);
        assert!(ahead(&disk) > 0);
    }

    #[test]
    fn a_machine_with_another_cpu_has_its_units_as_long_as_the_translator() {
        let other = |translator| Identity {
            cpu: 5,
            ..by(translator)
        };
        let mut disk = Disk::default();
        for identity in [by(1), other(1), by(1), by(2), other(2)] {
            disk = run_by(disk, identity);
        }
        for identity in [by(1), other(1), by(2), other(2)] {
            assert_eq!(has_by(&disk, identity), PAGES.count(), "{identity:?}");
        }
        disk = run_by(disk, by(3));
        for (identity, stays) in [(by(1), false), (other(1), false), (other(2), true)] {
            assert_eq!(batches_by(&disk, identity) > 0, stays, "{identity:?}");
        }
    }

    #[test]
    fn what_goes_is_missed_by_nobody_who_knew_of_it() {
        let disk = run_by(run_by(Disk::default(), by(1)), by(2));
        // It was suspended with this file, and goes on when the third has had it.
        let asleep = Kept::open(&disk, by(1), few_rows(4));
        assert_eq!(
            asleep.get(PageDigest(0), Ctx(0), 3, &WORDS),
            Some(unit_by(1))
        );
        let third = Kept::open(&disk, by(3), few_rows(4));
        for page in PAGES {
            third.put(PageDigest(page), Ctx(0), 3, &unit_by(3), &WORDS);
        }
        assert!(third.save());
        rest_long(&third);
        assert!(third.save());
        assert_eq!(batches_by(&disk, by(1)), 0);
        for page in PAGES.skip(1) {
            assert_eq!(asleep.get(PageDigest(page), Ctx(0), 3, &WORDS), None);
            asleep.put(PageDigest(page), Ctx(0), 3, &unit_by(1), &WORDS);
        }
        rest_long(&asleep);
        assert!(asleep.save() && asleep.save());
        // Each finds its own or none: `has_by` looks at all that it gets.
        for translator in 1..4 {
            has_by(&disk, by(translator));
        }
    }

    #[test]
    fn a_disk_that_took_only_a_part_of_it_has_no_wrong_unit() {
        const HEADS: usize = 2 * ALIGN;
        let disk = run_by(run_by(Disk::default(), by(1)), by(2));
        let read = |disk: &Disk| {
            let mut all = vec![0; disk.size()];
            assert!(disk.file.read(0, &mut all));
            all
        };
        let put = |bytes: &[u8]| {
            let disk = Disk::default();
            let bytes = bytes.to_vec();
            disk.file.hand(Vec::from([Act::Write { to: 0, bytes }]));
            disk
        };
        let before = read(&disk);
        let after = read(&run_by(disk, by(3)));
        // The power fails: every other block that was given back is as it was, and so is what says where batches are, or not.
        for is_head_old in [false, true] {
            let mut torn = after.clone();
            for at in (HEADS..torn.len()).step_by(2 * ALIGN) {
                let block = at..at + ALIGN;
                if torn[block.clone()].iter().all(|byte| *byte == 0) {
                    torn[block.clone()].copy_from_slice(&before[block]);
                }
            }
            if is_head_old {
                torn[..HEADS].copy_from_slice(&before[..HEADS]);
            }
            let disk = put(&torn);
            has_by(&disk, by(1));
            assert_eq!(has_by(&disk, by(2)), PAGES.count());
            if !is_head_old {
                assert_eq!(has_by(&disk, by(3)), PAGES.count());
            }
            let disk = run_by(run_by(disk, by(3)), by(4));
            for (translator, has) in [(2, 0), (3, PAGES.count()), (4, PAGES.count())] {
                assert_eq!(has_by(&disk, by(translator)), has, "{translator}");
            }
            // Where the head was quicker than what goes, that stays until the ring comes round.
            assert_eq!(has_by(&disk, by(1)) == 0, is_head_old);
        }
    }

    /// The monitors up to 0.1.0-beta.2 write heads without it.
    #[test]
    fn who_does_not_know_which_translator_was_before_gives_nothing_back() {
        let mut disk = run_by(run_by(Disk::default(), by(1)), by(2));
        for slot in 0..2 {
            let mut head = vec![0; ALIGN];
            assert!(disk.file.read(slot * ALIGN, &mut head));
            // Behind the head and what it says of the newest list.
            head[ring::head_len() + 16..].fill(0);
            let (to, bytes) = (slot * ALIGN, head);
            disk.file.hand(Vec::from([Act::Write { to, bytes }]));
        }
        disk = run_by(disk, by(2));
        assert_eq!(has_by(&disk, by(1)), PAGES.count());
        disk = run_by(disk, by(3));
        assert_eq!(
            (has_by(&disk, by(1)), has_by(&disk, by(2))),
            (0, PAGES.count())
        );
    }
}
