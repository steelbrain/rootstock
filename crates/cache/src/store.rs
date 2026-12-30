//! Units kept across starts (docs/interfaces.md, section 7), in a file beside the virtual machine's
//! disk that only the monitor reads.
//!
//! It is a ring of batches (`ring`), each written whole, at a multiple of [`ALIGN`]. The oldest go to make room for the next:
//!
//! | Part | Contents |
//! |---|---|
//! | Header | [`MAGIC`], the [`Identity`], the batch's place in the ring, its length and number of records, a sum of these and the index |
//! | Index | For each record: the [`PageDigest`] of its ARM page, a sum of itself, its context, its length, the number of the start that wrote it, its `Kind`, and by six bits each the words that its units are entered at |
//! | Records | One after the other: units made from a page in a context, each as [`Image`] has it, or what is known of the page |
//!
//! Of the newest batches alone a start reads where the records are, from the listings of them, as the `table` has the rows of the others.
//! A record is read and checked when its page first runs. What a batch has of a page's quick units is one unit, if it is made from the
//! same words and not too large.
//! A batch of another identity, one that is torn or damaged, and a damaged record are passed over:
//! their pages are translated again. A file of zeros is a store with nothing in it.
//!
//! The sums are to notice what disks and machines that stop do: zeros, an end that is missing, bytes of an
//! earlier file or of another record. So a record's place in its batch and the identity count in its sum. They
//! are no help against somebody who writes to the file on purpose, who could write a right SHA-256 as well.
//!
//! The digest of a page only says where to look. A unit is good for the words it was made from, and
//! those are compared.
//!
//! A disk may give anything, so every part is copied first, and only
//! the copy is checked and used.
//!
//! Numbers are little-endian, and nothing is padded but a batch's end.

mod ends;
mod fetch;
mod kept;
mod last;
#[cfg(not(target_os = "none"))]
mod memory;
mod regions;
mod ring;
mod sums;
mod table;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::array::from_fn;
use core::fmt;
use core::mem::replace;
use core::ops::Range;
use core::slice;
use core::sync::atomic::{AtomicU64, Ordering};

use unit::Ctx;

use crate::Image;
use crate::queue::Queue;
pub use ends::Ends;
pub use fetch::{Counts, Fetched, Host, Part};
use image::join;
use image::reader::{Reader, Short};
pub use kept::{Act, All, Kept, Room, Sink, Tally};
pub use last::Begins;
#[cfg(not(target_os = "none"))]
pub use memory::InMemory;
pub use regions::Region;
pub use ring::{AT as HEADS_AT, Head};
use ring::{Blocks, Ring};
pub use sums::PageDigest;
use sums::sum;
use table::Filter;

/// A batch starts with this. Its last byte is the version of the form. Raise it too with the mend of any fault by which a wrong unit may
/// have got into a file, wherever that was: a monitor with the same translator goes on with the file, and no digest can know of it.
pub const MAGIC: [u8; 8] = *b"rootstk\x13";

/// Batches start at multiples of this.
pub const ALIGN: usize = 4096;

/// Why the bytes of a file aren't there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Miss {
    /// They come from a disk. Whoever asks later finds them, and does without them until then.
    Late,
    /// They can't be had.
    Gone,
}

/// Why they come later. What can't be had at all is as if it had never been written. Of two reasons the larger one is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Late {
    /// There was no memory for them. If they are more than there ever is, they don't come.
    Short,
    /// They come from a disk: [`Miss::Late`]. Or so much was read of late that they are made anew meanwhile.
    Away,
}

/// The bytes of a record. `None` if it isn't there any more, or damaged.
type Given = Result<Option<Vec<u8>>, Late>;

/// The file as it is now.
pub trait File: Sync {
    /// Its bytes. The number does not change. What was never written reads as zeros.
    fn size(&self) -> usize;

    /// Copies the bytes from `at` on, however long that takes. False if they can't be had; what `to` holds then means nothing.
    fn read(&self, at: usize, to: &mut [u8]) -> bool;

    /// The same for a vCPU while the machine runs, which never waits for a disk, and for all that it wants now. Which are there each says.
    fn look(&self, parts: &mut [Part]) {
        for part in parts {
            let had = self.read(part.at, &mut part.bytes);
            part.had = had.then_some(()).ok_or(Miss::Gone);
        }
    }

    /// In microseconds, if what a vCPU looks for may be [late](Miss::Late): so it knows when to ask again.
    fn now(&self) -> Option<u64> {
        None
    }

    /// So many zeros, for units that are to be read. `None`: there is no memory to spare, and they are made without the file. What several
    /// vCPUs read of large pages at the same time is more than a small machine has.
    fn memory(&self, len: usize) -> Option<Vec<u8>> {
        fetch::zeros(len)
    }
}

impl dyn File + '_ {
    /// Looks for one part.
    fn one(&self, at: usize, len: usize) -> Result<Vec<u8>, Miss> {
        let mut part = [Part::new(at, len).ok_or(Miss::Gone)?];
        self.look(&mut part);
        let [Part { bytes, had, .. }] = part;
        had.map(|()| bytes)
    }
}

/// What units were made by and for. Units of another identity are of no use. What their bytes mean is a part of it that nobody has to
/// give: [`image::MADE_OF`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    /// Of the sources of all that makes units.
    pub units: u64,
    /// Of the translator's settings.
    pub settings: u64,
    /// The features of the host's CPU that the code uses.
    pub cpu: u64,
    /// The features that the guest's ID registers tell of.
    pub guest: u64,
}

/// In what an identity is another than that of whoever wrote to the file last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Differs([bool; PARTS.len()]);

/// What a start found in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// There is no file.
    Nothing,
    Empty,
    /// It is of an earlier version, or damaged where it begins.
    AnotherForm,
    /// It was written last for the same identity.
    Its,
    /// For another. What it has for that stays, but this start has no use for it.
    Others(Differs),
}

impl fmt::Display for Found {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Found::Nothing => f.write_str("there is none"),
            Found::Empty => f.write_str("it is empty"),
            Found::AnotherForm => f.write_str("it has another form, and begins anew"),
            Found::Its => f.write_str("it was written by the same translator"),
            Found::Others(differs) => write!(
                f,
                "it was written last by another translator, whose units are of no use here: other are {differs}"
            ),
        }
    }
}

/// The parts of an identity, as it is written.
const PARTS: [&str; 5] = [
    "the sources of what makes units",
    "the form of units",
    "the translator's settings",
    "the CPU's features",
    "the guest's features",
];

impl Differs {
    fn of(one: &[u8; IDENTITY], other: &[u8; IDENTITY]) -> Option<Differs> {
        let mut parts = one.chunks(8).zip(other.chunks(8));
        let differs = from_fn(|_| parts.next().is_some_and(|(one, other)| one != other));
        (one != other).then_some(Differs(differs))
    }
}

impl fmt::Display for Differs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts = PARTS.iter().zip(self.0).filter(|(_, differs)| *differs);
        for (n, (part, _)) in parts.enumerate() {
            f.write_str(if n == 0 { "" } else { ", " })?;
            f.write_str(part)?;
        }
        Ok(())
    }
}

/// What a record is. One that this monitor doesn't know is passed over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    /// The units that were made when somebody needed them.
    Quick,
    /// One unit that was made with more care.
    Optimized,
    /// A [`Profile`]. It is good for any monitor, so it is in a batch of its own, whose identity is always [`PROFILES`].
    Profile,
    /// As [`Kind::Quick`], and in place of all the page's quick ones before it.
    Anew,
    /// A [`Region`], in a record of the page that it is entered in.
    Region,
}

impl Kind {
    const fn of(code: u8) -> Option<Kind> {
        match code {
            0 => Some(Kind::Quick),
            1 => Some(Kind::Optimized),
            2 => Some(Kind::Profile),
            3 => Some(Kind::Anew),
            4 => Some(Kind::Region),
            _ => None,
        }
    }
}

/// The identity of the batches with profiles.
const PROFILES: [u8; IDENTITY] = [0xff; IDENTITY];

/// What earlier runs of a page have shown, for whoever makes units of it. The store doesn't look into it: whoever writes it says
/// in it by which rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile(Arc<[u8]>);

impl Profile {
    /// The bytes of one of a page's at most.
    pub const MOST: usize = 512;

    /// `None`: it is too long.
    #[must_use]
    pub fn new(bytes: &[u8]) -> Option<Profile> {
        (bytes.len() <= Profile::MOST).then(|| Profile::of_a_run(bytes))
    }

    /// The [note](last) of a run: there are two or three in a file, so it may be longer.
    fn of_a_run(bytes: &[u8]) -> Profile {
        Profile(bytes.into())
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

/// Magic, identity, place, length, count, 4 bytes to spare.
const FIXED: usize = 8 + IDENTITY + 8 + 8 + 4 + 4;
const IDENTITY: usize = 8 * PARTS.len();
/// What of an identity is the translator's: the first two parts. The others are the machine's.
const TRANSLATOR: usize = 8 * 2;
type Translator = [u8; TRANSLATOR];

fn translator(identity: &[u8; IDENTITY]) -> Translator {
    from_fn(|n| identity[n])
}

const HEADER: usize = FIXED + 8;
const INDEX_ROW: usize = 8 + 8 + 4 + 4 + 4 + 4 + 8;
/// The most records a batch has. So nobody makes room for more because of a damaged count.
const MOST_ROWS: usize = 1 << 16;

/// So many records a batch gets at most with its last page but one, so that its index is less than 64 KiB, or little more: that is
/// made in one piece.
const MOST_RECORDS: usize = 1_500;
/// A record is shorter than this.
const LONGEST: usize = 1 << 24;

/// Units and profiles on their way to the store.
#[derive(Default)]
pub struct Batch {
    pages_with: BTreeMap<(PageDigest, Ctx), OfPage>,
    /// The pages of all units, in the order they came. One counts for nothing if its page has got another unit since.
    pages: Queue<(u64, (PageDigest, Ctx))>,
    ages: u64,
    /// How many records it makes at most, and the bytes in them.
    records: usize,
    len: usize,
}

/// What a batch has of a page.
#[derive(Default)]
struct OfPage {
    /// The number of the start that used it last, if that isn't this one.
    start: Option<u32>,
    /// When it last got something.
    age: u64,
    quick: Vec<Image>,
    /// They stand for all quick ones that were written before.
    anew: bool,
    optimized: Vec<Image>,
    regions: Vec<Region>,
    profile: Option<Profile>,
}

impl OfPage {
    /// As in [`Batch`].
    fn records(&self) -> usize {
        usize::from(!self.quick.is_empty())
            + self.optimized.len()
            + self.regions.len()
            + usize::from(self.profile.is_some())
    }

    fn len(&self) -> usize {
        let units = self.quick.iter().chain(&self.optimized);
        let units: usize = units.map(|unit| unit.bytes().len()).sum();
        let regions: usize = self.regions.iter().map(regions::len).sum();
        units + regions + self.profile.as_ref().map_or(0, |its| its.0.len())
    }
}

impl Batch {
    /// Adds a unit made from the page with this digest. False, and nothing changes, if there is no memory for it.
    pub fn add(&mut self, page: PageDigest, ctx: Ctx, unit: &Image) -> bool {
        self.put_unit((page, ctx), unit, |its| &mut its.quick)
    }

    /// The same for one that was made with more care.
    fn add_optimized(&mut self, page: PageDigest, ctx: Ctx, unit: &Image) -> bool {
        self.put_unit((page, ctx), unit, |its| &mut its.optimized)
    }

    /// Adds one that is entered in this page, in place of what was to be written for the same entry.
    fn add_region(&mut self, page: PageDigest, ctx: Ctx, region: Region) {
        self.put((page, ctx), |its| {
            its.regions.retain(|other| !regions::is_for(other, &region));
            its.regions.push(region);
        });
    }

    /// From now on these are the quick units of a page, and those that were written before are not.
    fn renew(&mut self, page: PageDigest, ctx: Ctx, units: Vec<Image>) {
        self.put((page, ctx), |its| (its.quick, its.anew) = (units, true));
    }

    /// Adds what is known of a page, in place of what was to be written of it.
    fn add_profile(&mut self, page: PageDigest, ctx: Ctx, profile: Profile) {
        self.put((page, ctx), |its| its.profile.replace(profile));
    }

    /// The page gets something now.
    fn page(&mut self, page: (PageDigest, Ctx)) -> &mut OfPage {
        self.ages += 1;
        self.pages.push_back((self.ages, page));
        let its = self.pages_with.entry(page).or_default();
        its.age = self.ages;
        its.start = None;
        its
    }

    /// Each unit that is made comes here, under a lock that all vCPUs want, so the others of its page aren't looked at.
    fn put_unit(
        &mut self,
        page: (PageDigest, Ctx),
        unit: &Image,
        to: impl FnOnce(&mut OfPage) -> &mut Vec<Image>,
    ) -> bool {
        let its = self.page(page);
        let before = its.records();
        let done = push(to(its), unit);
        let records = its.records() - before;
        self.records += records;
        self.len += if done { unit.bytes().len() } else { 0 };
        done
    }

    fn put<T>(&mut self, page: (PageDigest, Ctx), act: impl FnOnce(&mut OfPage) -> T) -> T {
        let its = self.page(page);
        let before = (its.records(), its.len());
        let done = act(its);
        let now = (its.records(), its.len());
        self.records = self.records - before.0 + now.0;
        self.len = self.len - before.1 + now.1;
        done
    }

    /// Takes records out until there are as many bytes as that, or as many pages as a batch has, or all but those that
    /// got a unit after `age`. The pages that got nothing for longest come first, as more of the others is on its way.
    fn split(&mut self, bytes: usize, age: u64) -> Batch {
        let mut part = Batch::default();
        while part.size() < bytes
            && part.records < MOST_RECORDS
            && self.has_from(age)
            && let Some((_, page)) = self.pages.pop_front()
            && let Some(its) = self.pages_with.remove(&page)
        {
            let (records, len) = (its.records(), its.len());
            self.records -= records;
            part.records += records;
            self.len -= len;
            part.len += len;
            part.pages_with.insert(page, its);
        }
        part
    }

    /// Takes those back that a [split](Batch::split) took out, as if they had come now, before what came since.
    fn join(&mut self, part: Batch) {
        for (page, before) in part.pages_with {
            self.put(page, |its| {
                let since = replace(its, before);
                its.age = since.age;
                if since.anew {
                    (its.quick, its.anew) = (Vec::new(), true);
                }
                its.quick.extend(since.quick);
                its.optimized.extend(since.optimized);
                for region in since.regions {
                    its.regions.retain(|other| !regions::is_for(other, &region));
                    its.regions.push(region);
                }
                its.profile = since.profile.or(its.profile.take());
            });
        }
    }

    fn is_empty(&self) -> bool {
        self.pages_with.is_empty()
    }

    /// Whether a page got nothing after `age`. If so, the first of `pages` is the one for longest.
    fn has_from(&mut self, age: u64) -> bool {
        while let Some((first, page)) = self.pages.front() {
            if (self.pages_with.get(page)).is_some_and(|its| its.age == *first) {
                return *first <= age;
            }
            self.pages.pop_front();
        }
        false
    }

    /// The bytes it takes in memory, or about as many as it takes in the file at most: there, the quick units of a page are
    /// one.
    #[must_use]
    pub fn size(&self) -> usize {
        (HEADER + self.records * INDEX_ROW + self.len).next_multiple_of(ALIGN)
    }

    /// How many units it has, and pages of which something is known.
    fn count(&self) -> u64 {
        let of = |its: &OfPage| {
            let units = its.quick.len() + its.optimized.len() + its.regions.len();
            units + usize::from(its.profile.is_some())
        };
        self.pages_with.values().map(of).sum::<usize>() as u64
    }

    /// What the start with this number writes. None: there is no memory for it.
    fn written(&self, identity: &[u8; IDENTITY], start: u32) -> Option<Written> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(self.size()).ok()?;
        let first = HEADER + self.records * INDEX_ROW;
        bytes.resize(first, 0);
        let mut head = Vec::with_capacity(FIXED);
        head.extend(MAGIC);
        head.extend(identity);
        let place = place(identity);
        let mut rows = Vec::with_capacity(self.records * INDEX_ROW);
        let mut records = Vec::with_capacity(self.records);
        for (&(page, ctx), its) in &self.pages_with {
            let start = its.start.unwrap_or(start);
            let mut record = |bytes: &[u8], from: usize, kind: Kind, units: &[Image]| {
                let record = Record {
                    page,
                    sum: sum(place.wrapping_add(from as u64), &bytes[from..]).to_le_bytes(),
                    batch: 0,
                    start: from as u32,
                    len: (bytes.len() - from) as u32 | (kind as u32) << LONGEST.ilog2(),
                    ctx,
                    entries: units
                        .iter()
                        .flat_map(Image::entries)
                        .fold(0, |all, word| all | bit(word)),
                };
                rows.extend(record.row(start));
                records.push(record);
            };
            if !its.quick.is_empty() {
                let from = bytes.len();
                join(&its.quick, &mut bytes);
                let kind = [Kind::Quick, Kind::Anew][usize::from(its.anew)];
                record(&bytes, from, kind, &its.quick);
            }
            for unit in &its.optimized {
                let from = bytes.len();
                bytes.extend(unit.bytes());
                record(&bytes, from, Kind::Optimized, slice::from_ref(unit));
            }
            for region in &its.regions {
                let from = bytes.len();
                regions::write(region, &mut bytes);
                record(&bytes, from, Kind::Region, &[]);
            }
            if let Some(profile) = &its.profile {
                let from = bytes.len();
                bytes.extend(profile.bytes());
                record(&bytes, from, Kind::Profile, &[]);
            }
        }
        bytes.resize(bytes.len().next_multiple_of(ALIGN), 0);
        head.extend(0_u64.to_le_bytes());
        head.extend((bytes.len() as u64).to_le_bytes());
        head.extend((self.records as u32).to_le_bytes());
        head.extend([0; 4]);
        bytes[..FIXED].copy_from_slice(&head);
        bytes[HEADER..first].copy_from_slice(&rows);
        Some(Written { bytes, records })
    }

    /// Takes the units out that were made from this word of a page.
    fn outdate(&mut self, page: &(PageDigest, Ctx), word: u32) {
        if let Some(its) = self.pages_with.get_mut(page) {
            let before = (its.records(), its.len());
            for units in [&mut its.quick, &mut its.optimized] {
                units.retain(|unit| !unit.uses(word));
            }
            self.records = self.records - before.0 + its.records();
            self.len = self.len - before.1 + its.len();
        }
    }

    /// The quick units that it has of a page, and those that were made with more care, in the order they came.
    fn units(&self, page: &(PageDigest, Ctx)) -> [&[Image]; 2] {
        let its = self.pages_with.get(page);
        its.map_or([&[], &[]], |its| [&its.quick[..], &its.optimized])
    }

    fn regions(&self, page: &(PageDigest, Ctx)) -> &[Region] {
        self.pages_with.get(page).map_or(&[], |its| &its.regions)
    }

    /// Whether the page's quick units before those here count no more.
    fn is_anew(&self, page: &(PageDigest, Ctx)) -> bool {
        self.pages_with.get(page).is_some_and(|its| its.anew)
    }

    /// Notes that a page's units were used last in an earlier start.
    fn used_by(&mut self, page: &(PageDigest, Ctx), start: Option<u32>) {
        if let Some(its) = self.pages_with.get_mut(page) {
            its.start = start;
        }
    }

    fn has(&self, page: &(PageDigest, Ctx)) -> bool {
        self.pages_with.contains_key(page)
    }

    fn profile(&self, page: &(PageDigest, Ctx)) -> Option<&Profile> {
        self.pages_with.get(page)?.profile.as_ref()
    }
}

/// A batch as it goes to the file, and what a start finds of it there.
struct Written {
    bytes: Vec<u8>,
    records: Vec<Record>,
}

impl Written {
    fn blocks(&self) -> u64 {
        (self.bytes.len() / ALIGN) as u64
    }

    /// Says where it lies in the ring. Before that it is no batch.
    fn at(mut self, place: u32) -> Written {
        self.bytes[8 + IDENTITY..][..8].copy_from_slice(&u64::from(place).to_le_bytes());
        for record in &mut self.records {
            record.batch = place;
        }
        let first = HEADER + self.records.len() * INDEX_ROW;
        let sum = Index::sum(&self.bytes[..FIXED], &self.bytes[HEADER..first]);
        self.bytes[FIXED..HEADER].copy_from_slice(&sum);
        self
    }
}

/// Puts one more there, if there is memory for it.
fn push(units: &mut Vec<Image>, unit: &Image) -> bool {
    let has_room = units.try_reserve(1).is_ok();
    if has_room {
        units.push(unit.clone());
    }
    has_room
}

/// What is known of the file's records, but for where the newest are.
struct Store {
    /// Where the records of a batch count from for their sums: units, and profiles.
    places: [u64; 2],
    /// A bit for the pages that this run has asked for, by their digests. Two may have the same.
    used: Box<[AtomicU64]>,
}

/// Where a record is.
#[derive(Clone, Copy)]
struct Record {
    page: PageDigest,
    /// What it adds up to at its place.
    sum: [u8; 8],
    /// The place of its batch in the ring, and where the record is in the batch.
    batch: u32,
    start: u32,
    /// And its kind, in the highest 8 bits.
    len: u32,
    ctx: Ctx,
    /// The [bits](bit) of the words that its units are entered at. So a page of many records needs one or two of them read for a word.
    entries: u64,
}
const _: () = assert!(size_of::<Record>() == 40);

/// The one of 64 bits for a word: functions often start at multiples of four, so its low bits alone won't do.
const fn bit(word: u32) -> u64 {
    1 << (word.wrapping_mul(0x9e37_79b9) >> 26)
}

impl Record {
    fn key(&self) -> (PageDigest, Ctx) {
        (self.page, self.ctx)
    }

    fn kind(&self) -> Option<Kind> {
        Kind::of((self.len >> LONGEST.ilog2()) as u8)
    }

    /// With the page that it is [found by](salted).
    const fn salted(mut self, place: u64) -> Record {
        self.page = salted(self.page, place);
        self
    }

    fn is_profile(&self) -> bool {
        self.kind() == Some(Kind::Profile)
    }

    /// In which order they came to the file.
    fn order(&self) -> (u32, u32) {
        (self.batch, self.start)
    }

    fn bytes(&self) -> [u8; size_of::<Record>()] {
        let mut bytes = [0; size_of::<Record>()];
        bytes[..8].copy_from_slice(&self.page.0.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.sum);
        let numbers = [self.batch, self.start, self.len, self.ctx.0];
        for (to, number) in bytes[16..].chunks_mut(4).zip(numbers) {
            to.copy_from_slice(&number.to_le_bytes());
        }
        bytes[32..].copy_from_slice(&self.entries.to_le_bytes());
        bytes
    }

    fn of(bytes: [u8; size_of::<Record>()]) -> Record {
        let (eight, four) = (bytes.as_chunks::<8>().0, bytes.as_chunks::<4>().0);
        let number = |at: usize| u32::from_le_bytes(four[at]);
        Record {
            page: PageDigest(u64::from_le_bytes(eight[0])),
            sum: eight[1],
            batch: number(4),
            start: number(5),
            len: number(6),
            ctx: Ctx(number(7)),
            entries: u64::from_le_bytes(eight[4]),
        }
    }

    /// Where it is in its batch.
    fn range(&self) -> Range<usize> {
        let start = self.start as usize;
        start..start + self.len as usize % LONGEST
    }

    /// As the batch's index has it. `start`: the number of the start that used it last.
    fn row(&self, start: u32) -> [u8; INDEX_ROW] {
        let mut row = [0; INDEX_ROW];
        row[..8].copy_from_slice(&self.page.0.to_le_bytes());
        row[8..16].copy_from_slice(&self.sum);
        row[16..20].copy_from_slice(&self.ctx.0.to_le_bytes());
        row[20..24].copy_from_slice(&(self.range().len() as u32).to_le_bytes());
        row[24..28].copy_from_slice(&start.to_le_bytes());
        row[28] = (self.len >> LONGEST.ilog2()) as u8;
        row[32..].copy_from_slice(&self.entries.to_le_bytes());
        row
    }
}

/// So many bits [`Store::used`] has.
const USED: usize = 1 << 20;

/// A page as the table knows it, for units that count from `place`: those of another identity are never found by this one. The bits
/// are turned round for the [`table`]'s order.
const fn salted(page: PageDigest, place: u64) -> PageDigest {
    PageDigest((page.0 ^ place).reverse_bits())
}

/// The identity of the batches that are a [`Listing`].
const LISTS: [u8; IDENTITY] = [0xfe; IDENTITY];

/// Where the records of many batches are, in one piece: a batch without records of its own, but with those of the batches before it in its
/// bytes. So a start doesn't have to read the index of each: that of macOS had 1,500 to read, before the machine's first instruction.
///
/// Behind the header it has where the list before this one is, plus one, from which place on and up to which it lists, how many records,
/// a sum of all, and the [records](Record::bytes).
struct Listing {
    records: Vec<Record>,
    from: u64,
    to: u64,
    before: Option<u64>,
}

impl Listing {
    /// One is written for so many records, or a batch's more.
    const RECORDS: usize = 1_024;
    /// No more than this, or it is damaged.
    const MOST: usize = MOST_ROWS;
    /// As `from`: none is written.
    const NEVER: u64 = u64::MAX;
    const FIRST: usize = HEADER + 5 * 8;
    const ROW: usize = size_of::<Record>();

    /// Notes one more. Without memory for that nothing is listed any more: the next start reads the indexes.
    fn add(&mut self, record: &Record) {
        if self.from == Listing::NEVER || self.records.try_reserve(1).is_err() {
            self.give_up();
        } else {
            self.records.push(*record);
        }
    }

    /// There will be none any more in this run.
    fn give_up(&mut self) {
        (self.records, self.from) = (Vec::new(), Listing::NEVER);
    }

    /// Those of whole batches at the front, up to this place, for a list of their own.
    fn split(&mut self, end: u64) -> Listing {
        let most = self.records.len().min(Listing::RECORDS);
        let next = self.records.get(most).map(|next| next.batch);
        // Of the batch that goes on behind them none, or all if it is the first.
        let is_before = |its: &Record| next.is_none_or(|next| its.batch < next);
        let mut count = self.records.partition_point(is_before);
        if let Some(next) = next.filter(|_| count == 0) {
            count = self.records.partition_point(|its| its.batch <= next);
        }
        let to = self.records.get(count).map_or(end, |its| its.batch.into());
        let rest = self.records.split_off(count);
        Listing {
            records: replace(&mut self.records, rest),
            from: replace(&mut self.from, to),
            to,
            before: self.before,
        }
    }

    /// The table has the rows of all batches before this place.
    fn merged(&mut self, to: u64) {
        if self.from < to {
            self.records.retain(|its| u64::from(its.batch) >= to);
            self.from = to;
        }
    }

    /// The blocks that one of so many records takes.
    const fn blocks(records: usize) -> u64 {
        (Listing::FIRST + records * Listing::ROW).div_ceil(ALIGN) as u64
    }

    /// The bytes of one for this place. `None`: there is no memory for them.
    fn written(&self, place: u64) -> Option<Vec<u8>> {
        let len = Listing::blocks(self.records.len()) as usize * ALIGN;
        let mut bytes = fetch::zeros(len)?;
        let (first, rows) = bytes.split_at_mut(Listing::FIRST);
        for (to, record) in rows.as_chunks_mut().0.iter_mut().zip(&self.records) {
            *to = record.bytes();
        }
        let (fixed, its) = first.split_at_mut(HEADER);
        let numbers = [place, len as u64, 0].map(u64::to_le_bytes);
        let parts = [&MAGIC[..], &LISTS].into_iter();
        let parts = parts.chain(numbers.iter().map(|number| &number[..]));
        fixed[..FIXED].copy_from_slice(&parts.flatten().copied().collect::<Vec<u8>>());
        let header = Index::sum(&fixed[..FIXED], &[]);
        fixed[FIXED..].copy_from_slice(&header);
        let before = self.before.map_or(0, |place| place + 1);
        let numbers = [before, self.from, self.to, self.records.len() as u64];
        for (to, number) in its.as_chunks_mut().0.iter_mut().zip(numbers) {
            *to = number.to_le_bytes();
        }
        let rows = &rows[..self.records.len() * Listing::ROW];
        let all = sum(sum(place, &its[..32]), rows);
        its[32..].copy_from_slice(&all.to_le_bytes());
        Some(bytes)
    }

    /// The one at this place, if it is as it was written.
    fn read(file: &dyn File, ring: Blocks, place: u64) -> Option<Listing> {
        let at = ring.at(place);
        let left = ring.behind(place) as usize * ALIGN;
        // Mostly that is all of it.
        let mut bytes = fetch::zeros(left.min(Listing::blocks(Listing::RECORDS) as usize * ALIGN))?;
        if bytes.is_empty() || !file.read(at, &mut bytes) {
            return None;
        }
        let mut its = Reader(&bytes);
        let is_one = its.array().ok()? == MAGIC && its.array().ok()? == LISTS;
        let mut number = || its.array().ok().map(u64::from_le_bytes);
        let (its_place, len, rows, sound) = (number()?, number()?, number()?, number()?);
        let header = Index::sum(&bytes[..FIXED], &[]);
        if !is_one || its_place != place || rows != 0 || sound.to_le_bytes() != header {
            return None;
        }
        let [before, from, to, count, written] = [(); 5].map(|()| number());
        let (from, to, count) = (from?, to?, usize::try_from(count?).ok()?);
        let blocks = Listing::blocks(count.min(Listing::MOST));
        if count > Listing::MOST || len != blocks * ALIGN as u64 || len > left as u64 {
            return None;
        }
        let had = bytes.len();
        if had < len as usize {
            bytes.try_reserve_exact(len as usize - had).ok()?;
            bytes.resize(len as usize, 0);
            if !file.read(at + had, &mut bytes[had..]) {
                return None;
            }
        }
        let rows = &bytes[Listing::FIRST..][..count * Listing::ROW];
        let all = sum(sum(place, &bytes[HEADER..][..32]), rows);
        if written? != all || from > to || to > place {
            return None;
        }
        let mut records = Vec::new();
        records.try_reserve_exact(count).ok()?;
        records.extend(rows.as_chunks().0.iter().map(|row| Record::of(*row)));
        Some(Listing {
            records,
            from,
            to,
            before: before?.checked_sub(1),
        })
    }
}

/// What a start finds.
struct Opened {
    store: Store,
    ring: Ring,
    filter: Filter,
    /// Where the records of the newest batches are, by the pages that they are found by.
    newest: Vec<Record>,
    /// From this place on they are left out.
    unnoted: Option<u64>,
    /// Those of them that no list has.
    unlisted: Listing,
    /// Whether there was a file, and what in it.
    found: Found,
}

impl Store {
    /// Reads what a start needs. `most`: so many rows of the newest batches there is room for.
    fn open(file: &dyn File, wanted: &[[u8; IDENTITY]; 2], most: usize) -> Opened {
        let (mut ring, is_known) = Ring::open(file);
        let mut first = [0; 8];
        let is_empty = !file.read(0, &mut first) || first == [0; 8];
        let found = match (is_known, ring.taken_by(&wanted[0])) {
            (true, None) => Found::Its,
            (true, Some(differs)) => Found::Others(differs),
            (false, _) if file.size() == 0 => Found::Nothing,
            (false, _) if is_empty => Found::Empty,
            (false, _) => Found::AnotherForm,
        };
        let filter = Filter::open(file, ring.shape(), ring.wide());
        let store = Store {
            places: wanted.each_ref().map(|wanted| place(wanted)),
            used: (0..USED / 64).map(|_| AtomicU64::new(0)).collect(),
        };
        let (mut newest, mut unnoted) = (Vec::new(), None);
        let places = ring.unmerged();
        ring.reaches(places.start);
        let mut add = |record: Record| {
            if newest.len() < most && newest.try_reserve(1).is_ok() {
                newest.push(record);
            } else {
                unnoted.get_or_insert(record.batch.into());
            }
        };
        // The newest list first, which says where the one before it is. They count if they go back to what the table has.
        let (mut lists, mut from) = (Vec::new(), None);
        let mut next = ring.listed();
        while from.is_none_or(|from| from > places.start)
            && let Some(at) = next.filter(|at| places.contains(at))
            && lists.last().is_none_or(|(before, _)| at < *before)
            && let Some(list) = Listing::read(file, ring.blocks(), at)
            && from.is_none_or(|from| from == list.to)
            && list.to <= at
        {
            (from, next) = (Some(list.from), list.before);
            lists.push((at, list));
        }
        if from.is_none_or(|from| from > places.start) {
            lists.clear();
        }
        let last = lists.first().map(|(at, list)| (*at, list.to));
        for (_, list) in lists.into_iter().rev() {
            let its = list.records.into_iter();
            its.filter(|record| places.contains(&record.batch.into()))
                .for_each(&mut add);
        }
        let mut unlisted = Listing {
            records: Vec::new(),
            from: last.map_or(places.start, |(_, to)| to.max(places.start)),
            to: 0,
            before: last.map(|(at, _)| at),
        };
        let mut at = unlisted.from;
        while at < places.end {
            let Ok(index) = Index::read(file, ring.blocks(), at) else {
                at = Store::next(file, ring.blocks(), at + 1..places.end);
                continue;
            };
            // Whoever made it: the table is for all.
            let its = place(&index.identity);
            for (record, _) in index.records(at) {
                let record = record.salted(its);
                add(record);
                unlisted.add(&record);
            }
            at += (index.len / ALIGN) as u64;
            ring.reaches(at);
        }
        Opened {
            store,
            ring,
            filter,
            newest,
            unnoted,
            unlisted,
            found,
        }
    }

    /// The first of these places that a batch may be at. Behind the last one there is mostly nothing.
    fn next(file: &dyn File, ring: Blocks, places: Range<u64>) -> u64 {
        const LOOKS: u64 = 64;
        let mut at = places.start;
        while at < places.end {
            let blocks = LOOKS.min(places.end - at).min(ring.behind(at));
            let mut bytes = vec![0; blocks as usize * ALIGN];
            if !file.read(ring.at(at), &mut bytes) {
                return at;
            }
            if let Some(n) = bytes.chunks(ALIGN).position(|its| its.starts_with(&MAGIC)) {
                return at + n as u64;
            }
            at += blocks;
        }
        at
    }

    /// The pages that a page's units are found by, and what is known of it.
    fn salted(&self, (page, ctx): (PageDigest, Ctx)) -> [(PageDigest, Ctx); 2] {
        self.places.map(|place| (salted(page, place), ctx))
    }

    /// Notes that this run has asked for a page.
    fn use_page(&self, page: PageDigest) {
        let bit = page.0 as usize % USED;
        self.used[bit / 64].fetch_or(1 << (bit % 64), Ordering::Relaxed);
    }

    /// Whether this run has asked for a page.
    fn is_used(&self, page: PageDigest) -> bool {
        let bit = page.0 as usize % USED;
        self.used[bit / 64].load(Ordering::Relaxed) >> (bit % 64) & 1 != 0
    }

    /// The bytes of these records, each with where its batch lies in the file. `None` if one isn't as it was written, or there is another now.
    /// One for which there is no memory just now is [`Late::Short`], and is found another time.
    fn read(&self, file: &dyn File, records: &[(usize, &Record)]) -> Vec<Given> {
        let mut parts = Vec::with_capacity(records.len());
        let mut are_short = Vec::with_capacity(records.len());
        for (batch, record) in records {
            let range = record.range();
            // Before there is room made for it: the end may be missing.
            let is_there = batch + range.end <= file.size();
            let bytes = is_there.then(|| file.memory(range.len()));
            are_short.push(bytes == Some(None));
            // This one is as good as none.
            let none = || Part {
                at: 0,
                bytes: Vec::new(),
                had: Err(Miss::Gone),
            };
            let part = bytes.flatten();
            parts.push(part.map_or_else(none, |bytes| Part::with(batch + range.start, bytes)));
        }
        if !are_short.iter().all(|is_short| *is_short) {
            file.look(&mut parts);
        }
        let check = |((part, is_short), (_, record)): ((Part, bool), &(usize, &Record))| {
            if is_short {
                return Err(Late::Short);
            }
            match part.had {
                Ok(()) => {}
                Err(Miss::Late) => return Err(Late::Away),
                Err(Miss::Gone) => return Ok(None),
            }
            let place = self.places[usize::from(record.is_profile())];
            let place = place.wrapping_add(record.start.into());
            let its_sum = sum(place, &part.bytes).to_le_bytes();
            Ok((its_sum == record.sum).then_some(part.bytes))
        };
        let parts = parts.into_iter().zip(are_short);
        parts.zip(records).map(check).collect()
    }
}

/// A record of a file that isn't as it was written, though its batch's index says that it is there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Torn {
    /// Where its batch begins in the file, and how many records are before it there.
    pub batch: usize,
    pub number: usize,
    /// Where its bytes are in the file.
    pub bytes: Range<usize>,
}

/// How many records a file has, and those that are [`Torn`]. A machine makes the units of these once more, so they cost time alone. For whoever checks
/// that a machine which had the time to finish has left none.
pub fn torn(file: &dyn File) -> (usize, Vec<Torn>) {
    let (ring, _) = Ring::open(file);
    let (mut count, mut torn) = (0, Vec::new());
    let (mut at, end) = (ring.places().start, ring.places().end);
    while at < end {
        let Ok(index) = Index::read(file, ring.blocks(), at) else {
            at += 1;
            continue;
        };
        let (batch, place) = (ring.blocks().at(at), place(&index.identity));
        for (number, (record, _)) in index.records(at).enumerate() {
            let range = record.range();
            let bytes = batch + range.start..batch + range.end;
            let its = file
                .one(bytes.start, bytes.len())
                .map(|its| sum(place.wrapping_add(record.start.into()), &its).to_le_bytes());
            count += 1;
            if its != Ok(record.sum) {
                torn.push(Torn {
                    batch,
                    number,
                    bytes,
                });
            }
        }
        at += (index.len / ALIGN) as u64;
    }
    (count, torn)
}

/// Goes over the units of a file but for those of [regions](Region), by whatever translator. For whoever counts what units are like.
///
/// The caller knows that a monitor of the same sources wrote it: a program can't tell, as [`image::MADE_OF`] also says for which target and with
/// which settings the compiler made it. Most units of other sources are left out as broken, but some may be read as what they aren't.
pub fn units(file: &dyn File, mut each: impl FnMut(&Image)) {
    let (ring, _) = Ring::open(file);
    let (mut at, end) = (ring.places().start, ring.places().end);
    while at < end {
        let Ok(index) = Index::read(file, ring.blocks(), at) else {
            at += 1;
            continue;
        };
        let has_units = |kind| matches!(kind, Kind::Quick | Kind::Anew | Kind::Optimized);
        for (record, _) in index.records(at) {
            if record.kind().is_some_and(has_units)
                && let range = record.range()
                && let Ok(bytes) = file.one(ring.blocks().at(at) + range.start, range.len())
            {
                Image::all_of(&Arc::new(bytes), 0).for_each(|unit| each(&unit));
            }
        }
        at += (index.len / ALIGN) as u64;
    }
}

/// The identities of the batches that count: those with units, and with profiles.
fn wanted(identity: &Identity) -> [[u8; IDENTITY]; 2] {
    let Identity {
        units,
        settings,
        cpu,
        guest,
    } = *identity;
    let mut its = [0; IDENTITY];
    let parts = [units, image::MADE_OF, settings, cpu, guest];
    for (to, part) in its.chunks_mut(8).zip(parts) {
        to.copy_from_slice(&part.to_le_bytes());
    }
    [its, PROFILES]
}

/// A whole batch's index.
struct Index {
    identity: [u8; IDENTITY],
    /// The whole batch's.
    len: usize,
    rows: Vec<[u8; INDEX_ROW]>,
}

impl Index {
    /// The index of the batch with this place in the ring, if there is one. For the machine's start.
    fn read(file: &dyn File, ring: Blocks, its_place: u64) -> Result<Index, Short> {
        let read = |at: usize, to: &mut [u8]| file.read(at, to).then_some(()).ok_or(Miss::Gone);
        Index::by(read, ring, its_place).map_err(|_| Short)
    }

    /// The same while the machine runs.
    fn look(file: &dyn File, ring: Blocks, its_place: u64) -> Result<Index, Miss> {
        let read = |at: usize, to: &mut [u8]| {
            to.copy_from_slice(&file.one(at, to.len())?);
            Ok(())
        };
        Index::by(read, ring, its_place)
    }

    fn by(
        read: impl Fn(usize, &mut [u8]) -> Result<(), Miss>,
        ring: Blocks,
        its_place: u64,
    ) -> Result<Index, Miss> {
        let mut had = Ok(());
        let look = |at: usize, to: &mut [u8]| {
            had = read(at, to);
            had.is_ok()
        };
        let index = Index::read_by(look, ring, its_place);
        had.and(index.map_err(|_| Miss::Gone))
    }

    fn read_by(
        mut read: impl FnMut(usize, &mut [u8]) -> bool,
        ring: Blocks,
        its_place: u64,
    ) -> Result<Index, Short> {
        // Mostly the rows are in it as well.
        let mut first = vec![0; ALIGN];
        let at = ring.at(its_place);
        let left = ring.behind(its_place) as usize * ALIGN;
        if left < ALIGN || !read(at, &mut first) {
            return Err(Short);
        }
        let (head, first) = first.split_at(HEADER);
        let mut its = Reader(head);
        if its.array()? != MAGIC {
            return Err(Short);
        }
        let identity = its.array()?;
        if u64::from_le_bytes(its.array()?) != its_place {
            return Err(Short);
        }
        let len = usize::try_from(u64::from_le_bytes(its.array()?)).map_err(|_| Short)?;
        let count = its.u32()? as usize;
        its.u32()?;
        let written = its.array()?;
        if count > MOST_ROWS || count * INDEX_ROW > left - HEADER {
            return Err(Short);
        }
        let mut rows = Vec::new();
        rows.try_reserve_exact(count).map_err(|_| Short)?;
        rows.resize(count, [0; INDEX_ROW]);
        let (to, others) = {
            let bytes = rows.as_flattened_mut();
            bytes.split_at_mut(bytes.len().min(first.len()))
        };
        to.copy_from_slice(&first[..to.len()]);
        if !others.is_empty() && !read(at + ALIGN, others) {
            return Err(Short);
        }
        let sizes = HEADER + rows.as_flattened().len()..=left;
        let sound = sizes.contains(&len) && len.is_multiple_of(ALIGN);
        if !sound || Index::sum(&head[..FIXED], rows.as_flattened()) != written {
            return Err(Short);
        }
        Ok(Index {
            identity,
            len,
            rows,
        })
    }

    /// What the header says that it and the rows add up to.
    fn sum(fixed: &[u8], rows: &[u8]) -> [u8; 8] {
        sum(sum(0, fixed), rows).to_le_bytes()
    }

    /// Where the records are of a batch with this place, each with the number of the start that used it last.
    fn records(&self, place: u64) -> impl Iterator<Item = (Record, u32)> {
        let mut next = HEADER + size_of_val(&*self.rows);
        let records = self.rows.iter().map_while(move |row| {
            let mut read = Reader(row);
            let (page, sum) = (read.array().ok()?, read.array().ok()?);
            let (ctx, len) = (read.u32().ok()?, read.u32().ok()?);
            let (start, [kind, ..]) = (read.u32().ok()?, read.array::<4>().ok()?);
            let entries = u64::from_le_bytes(read.array().ok()?);
            let from = next;
            next = next.checked_add(len as usize)?;
            let is_known = Kind::of(kind).is_some() && (len as usize) < LONGEST;
            let record = Record {
                page: PageDigest(u64::from_le_bytes(page)),
                sum,
                batch: u32::try_from(place).ok()?,
                start: u32::try_from(from).ok()?,
                len: len | u32::from(kind) << LONGEST.ilog2(),
                ctx: Ctx(ctx),
                entries,
            };
            Some(is_known.then_some((record, start)))
        });
        records.flatten()
    }
}

/// Where a batch's records count from for their sums. So one of another identity, which was there before, has another sum.
fn place(identity: &[u8]) -> u64 {
    sum(0, identity)
}

/// A file that is here already.
#[cfg(test)]
pub(crate) struct Bytes<'a>(pub(crate) &'a [u8]);

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    use alloc::sync::Arc;

    use unit::{
        EntryPoint, Exit, FlagsAt, Home, HostFlags, Low, MapId, RegisterMap, Reloc, Row, Stub, Unit,
    };

    use crate::Key;
    use crate::tests::{Bench, bench_of};
    use image::STUBS;

    use super::*;

    pub(super) const IDENTITY: Identity = Identity {
        units: 1,
        settings: 2,
        cpu: 3,
        guest: 4,
    };

    /// The page that units are made from.
    pub(super) const WORDS: [u32; 16] = [7, 6, 5, 4, 3, 2, 1, 0, 8, 9, 10, 11, 12, 13, 14, 15];

    impl File for Bytes<'_> {
        fn size(&self) -> usize {
            self.0.len()
        }
        fn read(&self, at: usize, to: &mut [u8]) -> bool {
            let from = self.0.get(at..).and_then(|rest| rest.get(..to.len()));
            from.map(|from| to.copy_from_slice(from)).is_some()
        }
    }

    /// A file that turns into zeros after so many bytes were read, but for those in blocks that have nothing else.
    struct Failing<'a>(&'a [u8], AtomicUsize);

    impl File for Failing<'_> {
        fn size(&self) -> usize {
            self.0.len()
        }
        fn read(&self, at: usize, to: &mut [u8]) -> bool {
            for (from, to) in (at..).step_by(ALIGN).zip(to.chunks_mut(ALIGN)) {
                let its = &self.0[from..][..to.len()];
                to.fill(0);
                if *its != *to {
                    let left = self.1.load(Relaxed);
                    self.1.store(left.saturating_sub(its.len()), Relaxed);
                    let count = left.min(its.len());
                    to[..count].copy_from_slice(&its[..count]);
                }
            }
            true
        }
    }

    /// A unit with every kind of flags, home, stub and relocation.
    pub(super) fn full(target: i64) -> Unit {
        let flags = [
            FlagsAt::Saved,
            FlagsAt::Borrow,
            FlagsAt::Carry,
            FlagsAt::Logic,
            FlagsAt::FpCompare { swapped: false },
            FlagsAt::FpCompare { swapped: true },
            FlagsAt::SavedAnd(HostFlags(0x41)),
        ];
        let row = |(at, &flags): (u32, _)| Row {
            host: at,
            word: 3 + at,
            len: 2,
            flags,
            map: MapId(at as u16 % 2),
            commit: 0x1234,
            enter: at % 2 == 0,
        };
        let stubs = STUBS
            .into_iter()
            .chain([Stub::Op(0), Stub::Op(u16::MAX), Stub::Mem(7)]);
        let mut relocs: Vec<Reloc> = stubs.map(|id| Reloc::Stub { at: 8, id }).collect();
        relocs.extend([
            Reloc::GuestPc { at: 8, add: -4 },
            Reloc::Known {
                at: 8,
                id: u32::MAX,
            },
        ]);
        let mut x = [Home::Slot; 32];
        x[0] = Home::Reg(3);
        x[1] = Home::Smallest(31);
        Unit {
            code: vec![0, 0, 0, unit::JMP, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            used: core::iter::once(3..11).collect(),
            entries: vec![
                EntryPoint { word: 3, host: 0 },
                EntryPoint { word: 9, host: 7 },
            ],
            side: (0..).zip(&flags).map(row).collect(),
            maps: vec![RegisterMap {
                x,
                v: [Home::Reg(31); 32],
                made: Vec::new(),
            }],
            exits: vec![Exit {
                host: 3,
                target,
                stays: false,
            }],
            relocs,
            is_region: false,
            low: [(0, 3, false), (0, 0, true), (4, 31, true)]
                .map(|(first, register, from_64)| Low {
                    first,
                    last: 7,
                    register,
                    from_64,
                })
                .to_vec(),
        }
    }

    const ONE: PageDigest = PageDigest(1);
    const TWO: PageDigest = PageDigest(2);

    fn image(unit: &Unit) -> Image {
        Image::new(unit, &WORDS).unwrap()
    }

    /// A file with a few batches.
    struct Batches {
        bytes: Vec<u8>,
        ring: Ring,
    }

    /// Where the first of them is: behind two heads, and a block each of the filter and the table.
    const FIRST: usize = 4 * ALIGN;

    impl Batches {
        fn new() -> Batches {
            let bytes = vec![0; 22 * ALIGN];
            let (ring, _) = Ring::open(&Bytes(&bytes));
            Batches { bytes, ring }
        }

        fn add(&mut self, identity: &Identity, units: &[(PageDigest, Ctx, &Unit)]) {
            let mut batch = Batch::default();
            for (page, ctx, unit) in units {
                assert!(batch.add(*page, *ctx, &image(unit)));
            }
            let written = batch.written(&wanted(identity)[0], 1).unwrap();
            assert!(
                written.bytes.len() <= batch.size() && written.bytes.len().is_multiple_of(ALIGN)
            );
            let placed = self.ring.place(written.blocks()).unwrap();
            if let Some((at, head)) = placed.head {
                self.bytes[at..at + head.len()].copy_from_slice(&head);
            }
            let written = written.at(placed.place as u32);
            let at = self.ring.blocks().at(placed.place);
            self.bytes[at..at + written.bytes.len()].copy_from_slice(&written.bytes);
        }
    }

    fn file(batches: &[&[(PageDigest, Ctx, &Unit)]]) -> Vec<u8> {
        let mut file = Batches::new();
        for units in batches {
            file.add(&IDENTITY, units);
        }
        file.bytes
    }

    /// Where the file says that records are, by the order in it, whether they are in its table or not.
    pub(super) fn records(file: &dyn File) -> Vec<Record> {
        let Opened { ring, newest, .. } = Store::open(file, &wanted(&IDENTITY), usize::MAX);
        let slots = 0..ring.wide();
        let table = slots.flat_map(|slot| ring.shape().read(file, slot).unwrap());
        let mut all: Vec<Record> = table.chain(newest).collect();
        all.retain(|record| u64::from(record.batch) >= ring.first());
        all.sort_by_key(Record::order);
        all.dedup_by_key(|record| record.order());
        all
    }

    /// The records of a page's units.
    pub(super) fn units(file: &dyn File, page: PageDigest, ctx: Ctx) -> Vec<Vec<u8>> {
        let Opened { store, ring, .. } = Store::open(file, &wanted(&IDENTITY), usize::MAX);
        let [its, _] = store.salted((page, ctx));
        let mut records = records(file);
        records.retain(|record| record.key() == its);
        let read = |record: &Record| {
            let batch = ring.blocks().at(record.batch.into());
            store.read(file, &[(batch, record)]).remove(0).unwrap()
        };
        records.iter().filter_map(read).collect()
    }

    fn get(bytes: &[u8], page: PageDigest, ctx: Ctx) -> Vec<Unit> {
        found(&Bytes(bytes), page, ctx, &WORDS)
    }

    fn found(file: &dyn File, page: PageDigest, ctx: Ctx, words: &[u32]) -> Vec<Unit> {
        let unpacked = |record: Vec<u8>| {
            let record = Arc::new(record);
            let units = Image::all_of(&record, 0).filter(|unit| unit.is_of(words));
            units.map(|unit| unit.unit().unwrap()).collect::<Vec<_>>()
        };
        units(file, page, ctx)
            .into_iter()
            .flat_map(unpacked)
            .collect()
    }

    #[test]
    fn units_come_back_as_they_were_by_page_and_context() {
        let (a, b, c) = (full(-16), full(4 * i64::from(i32::MIN)), full(4));
        let first = [(TWO, Ctx(1), &a), (ONE, Ctx(0), &b), (ONE, Ctx(1), &c)];
        let bytes = file(&[&first, &[(TWO, Ctx(0), &c), (ONE, Ctx(0), &c)]]);
        assert_eq!(get(&bytes, ONE, Ctx(0)), [b, c.clone()]);
        assert_eq!(get(&bytes, TWO, Ctx(0)), [c]);
        assert_eq!(get(&bytes, TWO, Ctx(1)), [a]);
        assert_eq!(get(&bytes, ONE, Ctx(2)), []);
        assert_eq!(get(&[], ONE, Ctx(0)), []);
    }

    #[test]
    fn a_batch_knows_its_size_however_its_units_come() {
        let mut batch = Batch::default();
        for n in 0..12_usize {
            let mut unit = full(0);
            unit.code.extend(vec![0x90; 16 * n]);
            let (page, unit) = (PageDigest(n as u64 % 3), image(&unit));
            if n % 4 == 0 {
                batch.add_optimized(page, Ctx(0), &unit);
            } else {
                batch.add(page, Ctx(0), &unit);
            }
            let its = batch.pages_with.values();
            let sums = its.fold((0, 0), |sums, its| {
                (sums.0 + its.records(), sums.1 + its.len())
            });
            assert_eq!((batch.records, batch.len), sums, "{n}");
        }
    }

    #[test]
    fn units_of_another_identity_are_passed_over() {
        let (a, b) = (full(0), full(4));
        let others = [
            Identity {
                units: 9,
                ..IDENTITY
            },
            Identity {
                settings: 9,
                ..IDENTITY
            },
            Identity { cpu: 9, ..IDENTITY },
            Identity {
                guest: 9,
                ..IDENTITY
            },
        ];
        for other in others {
            let mut file = Batches::new();
            file.add(&other, &[(ONE, Ctx(0), &full(8))]);
            for unit in [&a, &b] {
                file.add(&IDENTITY, &[(ONE, Ctx(0), unit)]);
            }
            assert_eq!(get(&file.bytes, ONE, Ctx(0)), [a.clone(), b.clone()]);
            // They are for the monitor that made them.
            let store = Store::open(&Bytes(&file.bytes), &wanted(&other), usize::MAX).store;
            let [its, _] = store.salted((ONE, Ctx(0)));
            let records = records(&Bytes(&file.bytes));
            assert_eq!(
                records.iter().filter(|record| record.key() == its).count(),
                1
            );
        }
    }

    /// As a host that crashed while it wrote leaves it, and another went on behind it.
    #[test]
    fn a_torn_batch_costs_its_own_units_alone() {
        let (a, b, c) = (full(0), full(4), full(8));
        let of = |unit| [(ONE, Ctx(0), unit)];
        let whole = file(&[&of(&a), &of(&b), &of(&c)]);
        let units = [a.clone(), b, c.clone()];
        assert_eq!(get(&whole, ONE, Ctx(0)), units);
        for kept in (0..ALIGN).filter(|kept| kept % 7 == 0 || *kept < 1200) {
            let mut bytes = whole.clone();
            bytes[FIRST + ALIGN..][kept..ALIGN].fill(0);
            let found = get(&bytes, ONE, Ctx(0));
            assert!(
                found == units || found == [a.clone(), c.clone()],
                "{kept} bytes kept"
            );
        }
    }

    /// A monitor gives a batch's first block last, and its machine may end before or behind that.
    #[test]
    fn a_batch_without_its_first_block_is_not_there_and_the_next_one_goes_to_its_place() {
        let (a, b, c) = (full(0), full(4), full(8));
        let many: Vec<_> = (3..43).map(|page| (PageDigest(page), Ctx(0), &b)).collect();
        let mut whole = Batches::new();
        whole.add(&IDENTITY, &[(ONE, Ctx(0), &a)]);
        let place = whole.ring.end();
        whole.add(&IDENTITY, &many);
        let end = whole.ring.end();
        let at = whole.ring.blocks().at(place);
        assert!(end > place + 2, "{} blocks", end - place);
        assert_eq!(torn(&Bytes(&whole.bytes)), (41, Vec::new()));
        for is_there in [false, true] {
            let mut bytes = whole.bytes.clone();
            if !is_there {
                bytes[at..][..ALIGN].fill(0);
            }
            let ring = Store::open(&Bytes(&bytes), &wanted(&IDENTITY), usize::MAX).ring;
            assert_eq!(ring.end(), if is_there { end } else { place });
            let mut next = Batches { bytes, ring };
            next.add(&IDENTITY, &[(TWO, Ctx(0), &c)]);
            let count = if is_there { 42 } else { 2 };
            assert_eq!(torn(&Bytes(&next.bytes)), (count, Vec::new()));
            for (page, unit, is_there) in [
                (ONE, &a, true),
                (PageDigest(3), &b, is_there),
                (PageDigest(42), &b, is_there),
                (TWO, &c, true),
            ] {
                let found = get(&next.bytes, page, Ctx(0));
                assert_eq!(found.first(), is_there.then_some(unit));
            }
        }
        // The other way round its head says that all is there.
        whole.bytes[at + ALIGN..][..ALIGN].fill(0);
        let (count, torn) = torn(&Bytes(&whole.bytes));
        assert_eq!(count, 41);
        assert!(!torn.is_empty() && torn.iter().all(|record| record.batch == at));
    }

    #[test]
    fn a_changed_byte_never_gives_another_unit() {
        let (a, b) = (full(0), full(4));
        let bytes = file(&[&[(ONE, Ctx(0), &a), (TWO, Ctx(0), &b)]]);
        for at in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[at] ^= 0x10;
            for (page, unit) in [(ONE, &a), (TWO, &b)] {
                let found = get(&changed, page, Ctx(0));
                assert!(
                    found.is_empty() || found == slice::from_ref(unit),
                    "byte {at}"
                );
            }
        }
    }

    /// What disks and machines that stop leave: the index is whole, and a record is not what it says.
    #[test]
    fn a_record_that_is_zeros_older_or_anothers_is_passed_over() {
        let (a, b) = (full(0), full(4));
        let units = [(ONE, Ctx(0), &a), (TWO, Ctx(0), &b)];
        let bytes = file(&[&units]);
        let earlier = {
            let settings = IDENTITY.settings + 1;
            let mut file = Batches::new();
            file.add(
                &Identity {
                    settings,
                    ..IDENTITY
                },
                &units,
            );
            file.bytes
        };
        let len = |unit| {
            let mut bytes = Vec::new();
            join(&[image(unit)], &mut bytes);
            bytes.len()
        };
        assert_eq!(len(&a), len(&b));
        let len = len(&a);
        let index = FIRST + HEADER;
        let first = index + 2 * INDEX_ROW;
        let second = first + len;
        let left = |change: &dyn Fn(&mut [u8])| {
            let mut bytes = bytes.clone();
            change(&mut bytes);
            [ONE, TWO].map(|page| get(&bytes, page, Ctx(0)).len())
        };
        assert_eq!(left(&|_| ()), [1, 1]);
        assert_eq!(left(&|bytes| bytes[first..second].fill(0)), [0, 1]);
        assert_eq!(left(&|bytes| bytes[second + 64..].fill(0)), [1, 0]);
        assert_eq!(
            left(&|bytes| bytes.copy_within(first..second, second)),
            [1, 0]
        );
        let swap = |bytes: &mut [u8]| {
            let (one, other) = bytes[first..].split_at_mut(len);
            one.swap_with_slice(&mut other[..len]);
        };
        assert_eq!(left(&swap), [0, 0]);
        // The same units, but what comes before them says who made them, and that is not so.
        let head = |bytes: &mut [u8]| bytes[..first].copy_from_slice(&earlier[..first]);
        assert_eq!(left(&head), [0, 0]);
        let rows = |bytes: &mut [u8]| bytes[index..first].copy_from_slice(&earlier[index..first]);
        assert_eq!(left(&rows), [0, 0]);
    }

    /// The same words elsewhere in the page don't count, nor does a page of the same digest.
    #[test]
    fn a_unit_is_only_for_the_words_it_was_made_from() {
        let unit = full(0);
        let bytes = file(&[&[(ONE, Ctx(0), &unit)]]);
        let with = |words: &[u32]| found(&Bytes(&bytes), ONE, Ctx(0), words);
        for at in 0..WORDS.len() {
            let mut words = WORDS;
            words[at] ^= 1;
            let same = !unit.uses(at as u32);
            assert_eq!(with(&words).len(), usize::from(same), "word {at}");
        }
        assert_eq!(with(&WORDS[..11]).len(), 1);
        assert_eq!(with(&WORDS[..10]).len(), 0, "a shorter page");
        assert!(Image::new(&unit, &WORDS[..10]).is_err());
    }

    #[test]
    fn a_file_that_turns_into_zeros_between_two_bytes_gives_no_wrong_unit() {
        let (a, b) = (full(0), full(4));
        let bytes = file(&[&[(ONE, Ctx(0), &a), (ONE, Ctx(1), &b)]]);
        for left in 0.. {
            let file = Failing(&bytes, AtomicUsize::new(left));
            let units = found(&file, ONE, Ctx(1), &WORDS);
            assert!(units.is_empty() || units == slice::from_ref(&b), "{left}");
            if !units.is_empty() {
                assert!(left > 1000, "all that was read");
                break;
            }
        }
    }

    /// Has the sums of a batch of one record be right, as if it had been written so.
    fn seal(bytes: &mut [u8]) {
        let (head, records) = bytes[FIRST..].split_at_mut(HEADER + INDEX_ROW);
        let (fixed, rest) = head.split_at_mut(FIXED);
        let (its_sum, row) = rest.split_at_mut(8);
        let len = u32::from_le_bytes(*row[20..].first_chunk().unwrap());
        if let Some(record) = records.get(..len as usize) {
            let place =
                place(&fixed[8..][..super::IDENTITY]).wrapping_add((HEADER + INDEX_ROW) as u64);
            row[8..16].copy_from_slice(&sum(place, record).to_le_bytes());
        }
        its_sum.copy_from_slice(&Index::sum(fixed, row));
    }

    /// Places what may be wrong but for its sums, and asks for all that is kept about it.
    fn use_it(b: &Bench, unit: &Image) {
        let key = Key {
            frame: b.cache.tally().units,
            va_page: 0,
            ctx: Ctx(0),
        };
        let since = b.cache.now();
        let Ok((_, at)) = b.cache.place(key, since, None, unit, &b.at) else {
            return;
        };
        for host in at..at + unit.view().code.len() as u64 {
            // SAFETY: nobody else uses the cache.
            if let Some(origin) = unsafe { b.cache.origin(host) } {
                // SAFETY: the same.
                let _ = unsafe { b.cache.behind(&origin) };
            }
        }
        b.cache.compare(key.frame, since, &WORDS);
    }

    #[test]
    fn no_contents_make_the_reader_fail_otherwise_than_by_finding_nothing() {
        let bytes = file(&[&[(ONE, Ctx(0), &full(0))]]);
        let used = FIRST..bytes.iter().rposition(|byte| *byte != 0).unwrap();
        let b = bench_of(1 << 22);
        for at in used {
            for value in [0, 1, 0x7f, 0x80, 0xff] {
                let mut changed = bytes.clone();
                changed[at] = value;
                seal(&mut changed);
                let file = Bytes(&changed);
                for record in units(&file, ONE, Ctx(0)) {
                    for unit in Image::all_of(&Arc::new(record), 0) {
                        use_it(&b, &unit);
                    }
                }
            }
        }
    }
}
