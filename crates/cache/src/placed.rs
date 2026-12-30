//! What a vCPU needs to know of the unit that it leaves, and of the one it goes to, readable without the cache's
//! lock: every stub, fault and interrupt asks for the first, and most ask for the second.
//!
//! Whoever holds the lock writes what is known of a unit before anything leads to it, and that never changes. It
//! goes with the unit's memory, once every vCPU has been quiet since the drop. So a vCPU that is in a unit finds it.
//!
//! Where an address leads is in [`Known`], as in a lookup table: a drop takes it out before its moment, so whoever
//! finds a unit there may use it until its next `quiet`.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, Index, IndexMut, Range};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

use regret::Bound;
use unit::{Ctx, Row};

use crate::area::{Entries, Entry, fetch, load_16, store_16};
use crate::chunks::CHUNK;
use crate::orders::step;
use crate::regions::Region;
use crate::x86::{EXIT_CALL, EXIT_LEN, Guesses, REGION_FRONT, SHUT_LEN};
use crate::{Area, Found, InRegion, Key, NONE, Origin, State, UnitId, level};
use image::entered::Entered;
use image::{GRAIN, Named, Notes};

pub(crate) struct Placed {
    /// Of its page: a [`Key`], without the gap that has at its end.
    pub(crate) frame: u64,
    place: Place,
    pub(crate) ctx: Ctx,
    /// Offset in the area.
    pub(crate) at: u32,
    /// The bytes of the unit's own code, and [`IS_REGION`].
    code: u32,
    /// [`Notes`].
    pub(crate) notes: Bytes,
    /// What it was placed from, to compare with.
    #[cfg(feature = "checks")]
    pub(crate) image: crate::Image,
    /// Its page's words were its own in a copy that was begun behind this moment.
    #[cfg(feature = "checks")]
    pub(crate) since: AtomicU64,
}

/// There is less code than that.
const IS_REGION: u32 = 1 << 31;

/// Few units are regions, so a pointer of its own would be 8 bytes in each unit for nothing.
union Place {
    va_page: u64,
    /// With [`IS_REGION`], from a box: all of its pages. Its own is the first one.
    region: NonNull<Region>,
}

impl Drop for Placed {
    fn drop(&mut self) {
        if let Some(region) = self.region_at() {
            // SAFETY: `new` had it from a box, and nobody has a reference by now.
            drop(unsafe { Box::from_raw(region.as_ptr()) });
        }
    }
}

// There may be a million of them. What a monitor with `checks` has beside is for that alone.
#[cfg(not(feature = "checks"))]
const _: () = assert!(
    size_of::<Slot>() == 16 && size_of::<Held>() == 64,
    "what is known of a unit has grown"
);

/// A unit's [`Notes`] as they are kept: behind them is how many of their last bytes say where the code has ARM addresses. A page that moves
/// to another address needs only these, and to unpack the notes took most of the time, as they are in no CPU's cache by then.
pub(crate) fn to_keep(notes: &[u8]) -> Box<[u8]> {
    let len = Notes::of(notes).pcs_bytes().len();
    let len = u16::try_from(len).unwrap_or(UNPACK);
    let mut all = Vec::with_capacity(notes.len() + BEHIND);
    all.extend_from_slice(notes);
    all.extend_from_slice(&len.to_le_bytes());
    all.into()
}

const BEHIND: usize = size_of::<u16>();
/// There are so many that the notes themselves have to be asked.
const UNPACK: u16 = u16::MAX;

/// Notes [to keep](to_keep). They don't change, as in a `Box`, which would take 16 bytes in a [`Placed`] and not 12.
#[repr(C, packed(4))]
pub(crate) struct Bytes {
    at: NonNull<u8>,
    /// Of the notes alone.
    len: u32,
}

// SAFETY: it owns its bytes as a box does.
unsafe impl Send for Bytes {}
// SAFETY: nothing changes them.
unsafe impl Sync for Bytes {}

impl Bytes {
    /// Of bytes that [`to_keep`] made.
    pub(crate) fn new(bytes: Box<[u8]>) -> Bytes {
        let len = (bytes.len() - BEHIND) as u32;
        let is_all = len as usize + BEHIND == bytes.len();
        assert!(is_all, "a unit has 4 GiB of notes");
        Bytes {
            at: NonNull::from(Box::leak(bytes)).cast(),
            len,
        }
    }

    /// The notes and what is behind them.
    fn whole(&self) -> &[u8] {
        let len = self.len as usize + BEHIND;
        // SAFETY: `new` had them from a box of this length, which goes with `self`.
        unsafe { core::slice::from_raw_parts(self.at.as_ptr(), len) }
    }

    /// Those of the notes that say where the code has ARM addresses, or `None` if only the notes know.
    fn pcs(&self) -> Option<&[u8]> {
        let (rest, len) = self.whole().split_last_chunk()?;
        let len = u16::from_le_bytes(*len);
        let from = rest.len().checked_sub(len.into())?;
        (len != UNPACK).then(|| &rest[from..])
    }
}

impl Deref for Bytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.whole()[..self.len as usize]
    }
}

impl Drop for Bytes {
    fn drop(&mut self) {
        let len = self.len as usize + BEHIND;
        let its = ptr::slice_from_raw_parts_mut(self.at.as_ptr(), len);
        // SAFETY: `new` had it from this box, and nobody has a reference by now.
        drop(unsafe { Box::from_raw(its) });
    }
}

impl Placed {
    /// `code`: where its own begins in the area, and how long it is. A region's page is the first of its pages.
    pub(crate) fn new(
        key: Key,
        (at, len): (u32, u32),
        notes: Box<[u8]>,
        region: Option<Box<Region>>,
        #[cfg(feature = "checks")] image: &crate::Image,
    ) -> Placed {
        assert!(len < IS_REGION, "a unit has 2 GiB of code");
        let Key {
            frame,
            va_page,
            ctx,
        } = key;
        let (code, place) = match region {
            None => (len, Place { va_page }),
            Some(region) => {
                let region = NonNull::from(Box::leak(region));
                (len | IS_REGION, Place { region })
            }
        };
        Placed {
            frame,
            place,
            ctx,
            at,
            code,
            notes: Bytes::new(notes),
            #[cfg(feature = "checks")]
            image: image.clone(),
            // Until somebody says so, nothing is known of it. A region's words are not compared with those of its pages.
            #[cfg(feature = "checks")]
            since: AtomicU64::new(u64::MAX),
        }
    }

    /// The bytes of the unit's own code.
    pub(crate) fn code_len(&self) -> u32 {
        self.code & !IS_REGION
    }

    /// What it has beside if it is a region.
    pub(crate) fn region(&self) -> Option<&Region> {
        // SAFETY: from the box that `new` had, which goes with `self`, and nothing changes it.
        self.region_at().map(|region| unsafe { region.as_ref() })
    }

    fn region_at(&self) -> Option<NonNull<Region>> {
        if self.code & IS_REGION == 0 {
            return None;
        }
        // SAFETY: with this bit it is a region's.
        Some(unsafe { self.place.region })
    }

    pub(crate) fn va_page(&self) -> u64 {
        match self.region() {
            Some(region) => region.va_page(),
            // SAFETY: that of any other unit.
            None => unsafe { self.place.va_page },
        }
    }

    /// Its page.
    pub(crate) fn key(&self) -> Key {
        Key {
            frame: self.frame,
            va_page: self.va_page(),
            ctx: self.ctx,
        }
    }

    /// Its page's words are its own in a copy that was begun behind this moment.
    pub(crate) fn is_right(&self, since: crate::Moment) {
        #[cfg(feature = "checks")]
        self.since.store(since.0, Ordering::Relaxed);
        #[cfg(not(feature = "checks"))]
        let _ = since;
    }

    pub(crate) fn notes(&self) -> Notes<'_> {
        Notes::of(&self.notes)
    }

    /// Where its code has ARM addresses, by the end of its notes alone.
    pub(crate) fn pcs(&self) -> impl Iterator<Item = u32> {
        let its = self.notes.pcs();
        let its = its.unwrap_or_else(|| self.notes().pcs_bytes());
        Notes::pcs_in(its)
    }

    /// Where it is entered.
    pub(crate) fn entries(&self) -> Entered<'_> {
        Notes::entered(&self.notes)
    }

    /// Where its memory begins, in which there is a gate in front of the code.
    pub(crate) fn memory(&self) -> u32 {
        if self.region().is_some() {
            self.at - REGION_FRONT
        } else {
            self.at / GRAIN * GRAIN
        }
    }

    /// What its allocations take.
    pub(crate) fn kept(&self) -> usize {
        let region = self.region().map_or(0, |_| Region::KEPT);
        #[cfg(feature = "checks")]
        let region = region + self.image.kept_to_compare();
        kept(self.notes.whole()) + region
    }

    /// The address of a word, counted from its page on.
    pub(crate) fn address(&self, word: i32) -> u64 {
        self.va_page().wrapping_add_signed(i64::from(word) * 4)
    }

    /// The page that a word of it is in, and the word's address.
    fn place_of(&self, word: u32) -> (Key, u64) {
        let its = self.region().and_then(|region| region.place_of(word));
        its.unwrap_or_else(|| (self.key(), self.key().pc(word)))
    }
}

/// A unit that there is. It has a block of its own, so that the memory of those that went is anybody's.
struct Held {
    unit: Placed,
    /// For whoever holds the cache's lock alone.
    state: State,
}

/// What a [`UnitId`] names. It stays when its unit goes, as whoever has an old one asks for the generation.
struct Slot {
    /// How many units the slot has had before, and how often they fell asleep.
    generation: AtomicU32,
    /// That of the run of its unit's page, which says whether a vCPU may enter it, or [`NONE`]. Without a unit the next free slot.
    number: AtomicU32,
    /// From a box, or null.
    held: AtomicPtr<Held>,
}

impl Slot {
    /// The number of its page's run.
    fn run(&self) -> Option<u32> {
        step();
        let number = self.number.load(Ordering::Acquire);
        (number != NONE).then_some(number)
    }

    /// Its unit.
    ///
    /// # Safety
    ///
    /// Nobody takes the unit out or writes it while the reference is there.
    unsafe fn unit(&self) -> Option<&Placed> {
        step();
        let held = self.held.load(Ordering::Acquire);
        // SAFETY: `Units::put` had it from a box, which by the caller's word stays. The state beside it may be written meanwhile, so
        // there is a reference to the unit alone.
        (!held.is_null()).then(|| unsafe { &(*held).unit })
    }
}

const EMPTY: Entry = Entry { pc: 0, host: 0 };

/// The code of addresses that vCPUs went to, in the pages that are awake. An address has one place, which another
/// may take from it.
///
/// Its reader never sees half of an entry, and doesn't take its line from the other vCPUs: `load_16` and `store_16`
/// say why. ARM hosts keep no translated code, and only run the tests of this.
struct Known(Box<[UnsafeCell<Entry>]>);

// SAFETY: whoever reads or writes an entry while others may does so with one atomic access of 16 bytes.
unsafe impl Sync for Known {}

impl Known {
    /// A 128th of what the code takes, up to 4 MiB: a place for some 8 KiB of it.
    fn new(code: usize) -> Known {
        let places = (code / 8192).clamp(64, 1 << 18).next_power_of_two();
        Known((0..places).map(|_| UnsafeCell::new(EMPTY)).collect())
    }

    fn at(&self, ctx: Ctx, pc: u64) -> NonNull<Entry> {
        let of = u64::from(ctx.0).wrapping_mul(0xff51_afd7_ed55_8ccd);
        let mixed = (pc >> 2 ^ of).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let place = mixed >> (u64::BITS - self.0.len().ilog2());
        NonNull::from(&self.0[place as usize]).cast()
    }

    /// Stands for `other` at the place that `pc` has too: an entry doesn't say its context, but with another one it has another place.
    fn name_there(&self, ctx: Ctx, pc: u64, other: u64) -> u64 {
        regret::hash(&[self.at(ctx, pc).addr().get() as u64, other])
    }

    fn get(&self, ctx: Ctx, pc: u64) -> Entry {
        step();
        // SAFETY: an entry of the box, which is aligned.
        unsafe { load_16(self.at(ctx, pc)) }
    }

    /// One caller at a time.
    fn set(&self, ctx: Ctx, pc: u64, entry: Entry) {
        step();
        // SAFETY: an entry of the box, which is aligned, in memory that is written to.
        unsafe { store_16(self.at(ctx, pc), entry) };
    }
}

/// Values in chunks that are made as they are needed, and never move.
pub(crate) struct Chunked<T> {
    chunks: Box<[AtomicPtr<T>]>,
    /// Makes the values of one chunk: all of them in one call, as there are some thousand.
    values: Box<dyn Fn() -> Box<[T]> + Send + Sync>,
    its: PhantomData<Box<[T]>>,
}

impl<T> Chunked<T> {
    const EACH: usize = CHUNK / size_of::<T>();

    /// Of up to `most` values, each `value()` at first.
    pub(crate) fn new(most: usize, value: impl Fn() -> T + Send + Sync + 'static) -> Chunked<T> {
        let chunks = (0..most.div_ceil(Self::EACH)).map(|_| AtomicPtr::new(ptr::null_mut()));
        Chunked {
            chunks: chunks.collect(),
            values: Box::new(move || (0..Self::EACH).map(|_| value()).collect()),
            its: PhantomData,
        }
    }

    pub(crate) fn get(&self, index: u32) -> Option<&T> {
        self.chunk(index)?.get(index as usize % Self::EACH)
    }

    /// The chunk with `index`.
    fn chunk(&self, index: u32) -> Option<&[T]> {
        let chunk = self.chunks.get(index as usize / Self::EACH)?;
        let chunk = chunk.load(Ordering::Acquire);
        // SAFETY: `make` made it of a box of as many values, which stays for as long as `self`, and lends it to nobody mutably.
        (!chunk.is_null()).then(|| unsafe { core::slice::from_raw_parts(chunk, Self::EACH) })
    }

    /// Makes those that there aren't of these values, and gives all to `act`. Returns the bytes that took.
    fn each(&self, mut these: Range<u32>, mut act: impl FnMut(&T)) -> usize {
        let mut bytes = 0;
        while !these.is_empty() {
            bytes += self.make(these.start);
            let inside = these.start as usize % Self::EACH;
            let count = these.len().min(Self::EACH - inside);
            if let Some(chunk) = self.chunk(these.start) {
                chunk[inside..][..count].iter().for_each(&mut act);
            }
            these.start += count as u32;
        }
        bytes
    }

    /// Makes the chunk with `index`, if there is none and there may be one. Returns the bytes that took.
    pub(crate) fn make(&self, index: u32) -> usize {
        let Some(chunk) = self.chunks.get(index as usize / Self::EACH) else {
            return 0;
        };
        if !chunk.load(Ordering::Relaxed).is_null() {
            return 0;
        }
        let values = Box::into_raw((self.values)());
        let (none, order) = (ptr::null_mut(), Ordering::AcqRel);
        step();
        if chunk
            .compare_exchange(none, values.cast(), order, Ordering::Acquire)
            .is_err()
        {
            // SAFETY: somebody else was quicker, and nobody has seen this one.
            drop(unsafe { Box::from_raw(values) });
            return 0;
        }
        CHUNK
    }
}

impl<T> Drop for Chunked<T> {
    fn drop(&mut self) {
        for chunk in &mut self.chunks {
            let chunk = *chunk.get_mut();
            if !chunk.is_null() {
                let values = ptr::slice_from_raw_parts_mut(chunk, Self::EACH);
                // SAFETY: `make` got it from a box of as many values, and nobody else frees it.
                drop(unsafe { Box::from_raw(values) });
            }
        }
    }
}

struct Shared {
    slots: Chunked<Slot>,
    known: Known,
    /// The code areas of EL0 and EL1.
    areas: [Grains; 2],
}

impl Drop for Shared {
    fn drop(&mut self) {
        for slot in (0..).map_while(|slot| self.slots.get(slot)) {
            let held = slot.held.load(Ordering::Relaxed);
            if !held.is_null() {
                // SAFETY: `Units::put` had it from a box, and nobody else is left who knows of it.
                drop(unsafe { Box::from_raw(held) });
            }
        }
    }
}

/// Whose a place in an area is.
///
/// What a unit has there is one piece, or some: its own memory, and what is [lent](Units::lend) to it. Each begins with a [`GRAIN`] of its
/// own, whose first line has the number of its slot in bytes that no code takes. So there is a bit for each grain, and not a number. A
/// place in the middle looks back to where its piece begins, by 4 KiB at a time.
struct Grains {
    area: Entries,
    /// Whether a piece begins at each [`GRAIN`]. It may be gone. Written by whoever holds the lock.
    begins: Chunked<AtomicU64>,
}

/// More slots than this have no number in their pieces: half of a cache of the largest size may be units of one grain.
const MOST_SLOTS: u32 = 1 << 23;

impl Grains {
    fn new(area: &Area) -> Grains {
        let words = (area.len() / GRAIN).div_ceil(u64::BITS);
        Grains {
            area: area.entries(),
            begins: Chunked::new(words as usize, || AtomicU64::new(0)),
        }
    }

    /// Where the number is in the first line of a piece. The lowest bit of the first byte says which of the two it is.
    const fn number_at(is_lent: bool) -> [u32; 3] {
        if is_lent { [0, 58, 59] } else { [0, 1, 2] }
    }

    /// Notes that these bytes are a piece of a slot's unit. Nobody reads or runs them yet. Returns the bytes that took.
    fn begin(&self, piece: Range<u32>, slot: u32, is_lent: bool) -> usize {
        let [first, second, third, _] = (slot << 1 | u32::from(is_lent)).to_le_bytes();
        let places = Grains::number_at(is_lent);
        for (at, byte) in places.into_iter().zip([first, second, third]) {
            self.area.set_unread(piece.start + at, byte);
        }
        let grains = piece.start / GRAIN..piece.end.div_ceil(GRAIN);
        let words = grains.start / u64::BITS..grains.end.div_ceil(u64::BITS);
        let (mut bytes, mut word) = (0, words.start);
        bytes += self.begins.each(words, |its| {
            let first = word * u64::BITS;
            word += 1;
            let bits = grains.start.saturating_sub(first)..(grains.end - first).min(u64::BITS);
            let all = u64::MAX >> (u64::BITS - bits.len() as u32) << bits.start;
            let begins = if first <= grains.start {
                1 << bits.start
            } else {
                0
            };
            let old = its.load(Ordering::Relaxed);
            let new = old & !all | begins;
            if new != old {
                its.store(new, Ordering::Release);
            }
        });
        bytes
    }

    /// The slot of the unit whose piece last began in front of a place, or there.
    fn slot(&self, at: u32) -> Option<u32> {
        let grain = at / GRAIN;
        let mut word = grain / u64::BITS;
        let mut begins = self.begins(word)? & u64::MAX >> (u64::BITS - 1 - grain % u64::BITS);
        while begins == 0 {
            word = word.checked_sub(1)?;
            begins = self.begins(word)?;
        }
        let piece = (word * u64::BITS + begins.ilog2()) * GRAIN;
        let first = self.area.byte(piece);
        let [_, second, third] = Grains::number_at(first & 1 != 0);
        let [second, third] = [second, third].map(|at| self.area.byte(piece + at));
        Some(u32::from_le_bytes([first, second, third, 0]) >> 1)
    }

    fn begins(&self, word: u32) -> Option<u64> {
        Some(self.begins.get(word)?.load(Ordering::Acquire))
    }
}

impl Shared {
    fn slot(&self, slot: u32) -> Option<&Slot> {
        self.slots.get(slot)
    }

    /// The slot of the unit whose code `host` is in, and where that is in the unit.
    ///
    /// # Safety
    ///
    /// As for [`Left::origin`].
    unsafe fn at(&self, host: u64) -> Option<(u32, &Placed, u32)> {
        self.areas.iter().find_map(|area| {
            let offset = u32::try_from(host.checked_sub(area.area.run(0))?).ok()?;
            if offset >= area.area.len() {
                return None;
            }
            // SAFETY: the caller's word.
            let (slot, unit) = unsafe { self.of_grain(area, offset) }?;
            let inside = offset.checked_sub(unit.at)?;
            (inside < unit.code_len()).then_some((slot, unit, inside))
        })
    }

    /// The slot that a place in an area belongs to, and its unit.
    ///
    /// # Safety
    ///
    /// Nobody takes the unit out while the reference is there.
    unsafe fn of_grain(&self, area: &Grains, at: u32) -> Option<(u32, &Placed)> {
        let slot = area.slot(at)?;
        // SAFETY: the caller's word.
        Some((slot, unsafe { self.slot(slot)?.unit() }?))
    }

    /// The slot of the exit whose data is at a place in a level's area, and its unit. `None` if none can be there.
    ///
    /// # Safety
    ///
    /// As for `of_grain`.
    unsafe fn whose_exit(&self, level: usize, at: u32) -> Option<(u32, &Placed)> {
        // SAFETY: the caller's word.
        let (slot, unit) = unsafe { self.of_grain(&self.areas[level], at) }?;
        let first = unit.at + unit.code_len() + EXIT_CALL;
        let behind = at.checked_sub(first);
        // One of a guess is outside of the unit.
        let is_one = behind.is_some_and(|behind| behind.is_multiple_of(EXIT_LEN));
        (is_one || Guesses::may_have_exit(at)).then_some((slot, unit))
    }

    fn origin(
        &self,
        slot: u32,
        unit: &Placed,
        notes: &Notes<'_>,
        Named { row, map, made }: Named,
    ) -> Option<Origin> {
        let (key, pc) = unit.place_of(row.word);
        Some(Origin {
            unit: UnitId {
                slot,
                generation: self.slot(slot)?.generation.load(Ordering::Relaxed),
            },
            key,
            row,
            start: self.areas[level(unit.ctx)].area.run(unit.at + row.host),
            map,
            low: notes.low.at(row.host),
            region: made.map(|made| InRegion {
                first: unit.va_page(),
                made,
            }),
            pc,
            instruction: notes.source.word(row.word),
        })
    }
}

/// The slots, for whoever holds the cache's lock.
pub(crate) struct Units {
    shared: Arc<Shared>,
    bytes: usize,
    /// How many slots have ever had a unit.
    len: u32,
    /// The first of those that are free, or [`NONE`].
    free: u32,
}

/// What is known of a unit takes this, beside its notes.
pub(crate) const KEPT: usize = image::rounded(size_of::<Held>());

/// What the allocations of a unit with these [notes](to_keep) take, but for what a [region](Region::KEPT) has beside.
pub(crate) fn kept(notes: &[u8]) -> usize {
    KEPT + image::block(notes)
}

impl Units {
    /// Asks for what is known of these units, but for their notes.
    pub(crate) fn fetch(&self, slots: &[u32]) {
        let its = slots.iter().filter_map(|&slot| self.shared.slots.get(slot));
        its.clone().for_each(|slot| fetch(slot));
        its.for_each(|slot| fetch(slot.held.load(Ordering::Relaxed)));
    }

    /// Asks for all that [`Placed::pcs`] of these units reads.
    pub(crate) fn fetch_pcs(&self, slots: &[u32]) {
        self.fetch(slots);
        for &slot in slots {
            // Mostly there are fewer bytes of them than a line has, and they may be in two.
            let end = self.of(slot).notes.whole().as_ptr_range().end;
            fetch(end.wrapping_sub(1));
            fetch(end.wrapping_sub(24));
        }
    }

    pub(crate) fn new(areas: [&Area; 2]) -> Units {
        // Each unit has a grain of its own. Slots that are left out for good are more than rare.
        let code: usize = areas.map(|area| area.len() as usize).iter().sum();
        let most = code / GRAIN as usize;
        let empty = || Slot {
            generation: AtomicU32::new(0),
            number: AtomicU32::new(NONE),
            held: AtomicPtr::new(ptr::null_mut()),
        };
        let known = Known::new(code);
        Units {
            bytes: size_of_val(&*known.0),
            len: 0,
            free: NONE,
            shared: Arc::new(Shared {
                slots: Chunked::new(most, empty),
                known,
                areas: areas.map(Grains::new),
            }),
        }
    }

    /// The same, for vCPUs that are in units.
    pub(crate) fn left(&self) -> Left {
        Left(self.shared.clone())
    }

    /// The bytes of the slots and of what else is here, which only grow.
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    /// How many slots have ever had a unit: all that there are have lower numbers.
    pub(crate) fn len(&self) -> usize {
        self.len as usize
    }

    /// The slots that are free.
    #[cfg(all(test, not(feature = "orders")))]
    pub(crate) fn free(&self) -> impl Iterator<Item = u32> {
        let some = |slot: u32| (slot != NONE).then_some(slot);
        core::iter::successors(some(self.free), move |&slot| {
            some(self.shared.slot(slot)?.number.load(Ordering::Relaxed))
        })
    }

    /// The slot that the next unit gets. `None` if there can't be one more.
    pub(crate) fn next(&mut self) -> Option<u32> {
        if self.free != NONE {
            return Some(self.free);
        }
        if self.len >= MOST_SLOTS {
            return None;
        }
        self.bytes += self.shared.slots.make(self.len);
        self.shared.slot(self.len).map(|_| self.len)
    }

    pub(crate) fn get(&self, slot: u32) -> Option<&Placed> {
        // SAFETY: this is the only `Units`, and writing takes it mutably.
        unsafe { self.shared.slot(slot)?.unit() }
    }

    /// The unit in a slot known to be taken.
    pub(crate) fn of(&self, slot: u32) -> &Placed {
        match self.get(slot) {
            Some(unit) => unit,
            None => unreachable!("a slot in use has no unit"),
        }
    }

    /// Where a unit's memory begins, and how long it is. `has_gates`: vCPUs have marks.
    pub(crate) fn memory_of(&self, slot: u32, has_gates: bool) -> (u32, u32) {
        let (unit, stubs) = (self.of(slot), self[slot].stubs());
        let shut = if has_gates && unit.region().is_none() {
            SHUT_LEN
        } else {
            0
        };
        let from = unit.memory();
        let code = unit.at - from + unit.code_len();
        (from, code + stubs.iter().sum::<u32>() + shut)
    }

    /// The number of the run that the page of a slot's unit is in.
    pub(crate) fn run(&self, slot: u32) -> Option<u32> {
        self.shared.slot(slot)?.run()
    }

    /// Puts a unit that takes this memory, with its stubs, into the slot that [`Units::next`] said. `number`: that of its page's run.
    pub(crate) fn put(
        &mut self,
        slot: u32,
        memory: Range<u32>,
        number: Option<u32>,
        (unit, state): (Placed, State),
    ) {
        assert!(self.get(slot).is_none(), "a slot has two units");
        let area = &self.shared.areas[level(unit.ctx)];
        if let Some(its) = self.shared.slot(slot) {
            step();
            let next = its.number.swap(number.unwrap_or(NONE), Ordering::Relaxed);
            if self.free == slot {
                self.free = next;
            } else {
                assert!(slot == self.len, "a unit gets a slot that is not the next");
                self.len += 1;
            }
            let held = Box::into_raw(Box::new(Held { unit, state }));
            step();
            its.held.store(held, Ordering::Release);
        }
        self.bytes += area.begin(memory, slot, false);
    }

    /// Notes that a piece of an area outside of a slot's unit goes with it: whoever asks for an address there finds no other's unit,
    /// which might be written meanwhile. Nobody runs it yet.
    pub(crate) fn lend(&mut self, level: usize, piece: Range<u32>, slot: u32) {
        self.bytes += self.shared.areas[level].begin(piece, slot, true);
    }

    /// The slot of the unit that last had a piece of a level's area in front of a place, or there. It may be gone, and where somebody
    /// is about to place something the number may be any.
    pub(crate) fn last_at(&self, level: usize, at: u32) -> Option<u32> {
        self.shared.areas[level].slot(at)
    }

    /// Takes a unit out, that no vCPU is in any more, and frees its slot.
    pub(crate) fn take(&mut self, slot: u32) -> Option<Placed> {
        let its = self.shared.slot(slot)?;
        if its.held.load(Ordering::Relaxed).is_null() {
            return None;
        }
        // Before the memory is another's: by the old one somebody may still have the slot from when the unit was there.
        let is_named_anew = self.renew(slot);
        let its = self.shared.slot(slot)?;
        step();
        let held = its.held.swap(ptr::null_mut(), Ordering::AcqRel);
        // SAFETY: `put` had it from a box. This is the only `Units`, and it is borrowed mutably. Whoever reads by a `Left` has said
        // that this is not called meanwhile.
        let Held { unit, .. } = *unsafe { Box::from_raw(held) };
        // A generation that has gone round could name an old unit: leave the slot out.
        if is_named_anew {
            its.number.store(self.free, Ordering::Relaxed);
            self.free = slot;
        }
        Some(unit)
    }

    /// Makes a unit another key's, that no vCPU is in.
    pub(crate) fn give(&mut self, slot: u32, key: Key) {
        let Some(slot) = self.shared.slot(slot) else {
            return;
        };
        let held = slot.held.load(Ordering::Relaxed);
        if !held.is_null() {
            // SAFETY: this is the only `Units`, and it is borrowed mutably. No vCPU is in the unit, so none reads it.
            let unit = unsafe { &mut (*held).unit };
            assert!(unit.region().is_none(), "a region is of many pages");
            (unit.frame, unit.ctx) = (key.frame, key.ctx);
            unit.place = Place {
                va_page: key.va_page,
            };
        }
    }

    /// Its page is of another run now. Somebody may be reading that.
    pub(crate) fn renumber(&mut self, slot: u32, number: u32) {
        if let Some(slot) = self.shared.slot(slot) {
            step();
            slot.number.store(number, Ordering::Release);
        }
    }

    pub(crate) fn generation(&self, slot: u32) -> u32 {
        let slot = self.shared.slot(slot);
        slot.map_or(0, |slot| slot.generation.load(Ordering::Relaxed))
    }

    /// Lets no [`UnitId`] from before name the slot's unit. False if it has gone round.
    pub(crate) fn renew(&mut self, slot: u32) -> bool {
        let next = self.generation(slot).checked_add(1);
        if let (Some(next), Some(slot)) = (next, self.shared.slot(slot)) {
            step();
            slot.generation.store(next, Ordering::Release);
        }
        next.is_some()
    }

    /// The level and the slot of the unit that has a host address: its code, its stubs or its gates.
    #[cfg(feature = "checks")]
    pub(crate) fn whose(&self, host: u64) -> Option<(usize, u32)> {
        let areas = self.shared.areas.iter().enumerate();
        areas.into_iter().find_map(|(level, area)| {
            let at = u32::try_from(host.checked_sub(area.area.run(0))?).ok()?;
            // SAFETY: only this `Units` takes units out, and it is borrowed.
            let of = unsafe { self.shared.of_grain(area, at) };
            of.map(|(slot, _)| (level, slot))
        })
    }

    /// The slot of the exit whose data is at a place in a level's area, and its unit. `None` if none can be there.
    pub(crate) fn whose_exit(&self, level: usize, at: u32) -> Option<(u32, &Placed)> {
        // SAFETY: only this `Units` takes units out, and it is borrowed.
        unsafe { self.shared.whose_exit(level, at) }
    }

    /// Has a vCPU that goes to an address find its code, which is in a page that is awake.
    pub(crate) fn know(&mut self, key: &Key, to: Found, since: u64) {
        let entry = Entry {
            pc: to.pc,
            host: to.host,
        };
        let known = &self.shared.known;
        let before = known.get(key.ctx, to.pc);
        if before == entry {
            return;
        }
        known.set(key.ctx, to.pc, entry);
        if regret::ON {
            if before != EMPTY && before.pc != to.pc {
                regret::thrown(Bound::Known, known.name_there(key.ctx, to.pc, before.pc));
            }
            regret::needed(Bound::Known, known.name_there(key.ctx, to.pc, to.pc)).took(since);
        }
    }

    /// Has no vCPU find it any more, before its unit's generation is another or it is dropped.
    pub(crate) fn forget(&mut self, ctx: Ctx, pc: u64, host: u64) {
        let known = &self.shared.known;
        if known.get(ctx, pc) == (Entry { pc, host }) {
            known.set(ctx, pc, EMPTY);
        }
    }

    /// All that vCPUs find so.
    #[cfg(all(test, not(feature = "orders")))]
    pub(crate) fn all_known(&self) -> impl Iterator<Item = Entry> {
        let all = self.shared.known.0.iter();
        // SAFETY: an entry of the box, which is aligned.
        let all = all.map(|entry| unsafe { load_16(NonNull::from(entry).cast()) });
        all.filter(|entry| *entry != EMPTY)
    }

    /// Whether vCPUs find this by the address.
    pub(crate) fn knows(&self, ctx: Ctx, pc: u64, host: u64) -> bool {
        self.shared.known.get(ctx, pc) == Entry { pc, host }
    }

    /// The unit and the row that a host address is in.
    pub(crate) fn find_host(&self, host: u64) -> Option<(UnitId, Row)> {
        // SAFETY: only this `Units` takes units out, and it is borrowed.
        let (slot, unit, inside) = unsafe { self.shared.at(host) }?;
        let id = UnitId {
            slot,
            generation: self.generation(slot),
        };
        Some((id, unit.notes().row(inside)?.row))
    }

    /// The page and the address of the word that the code at a host address is of: the last one, if it is of several.
    pub(crate) fn last_word_at(&self, host: u64) -> Option<(Key, u64)> {
        // SAFETY: only this `Units` takes units out, and it is borrowed.
        let (_, unit, inside) = unsafe { self.shared.at(host) }?;
        let row = unit.notes().row(inside)?.row;
        Some(unit.place_of(row.word + u32::from(row.len) - 1))
    }
}

/// Of a slot without a unit.
static GONE: State = State::GONE;

impl Index<u32> for Units {
    type Output = State;

    /// The state of a slot's unit. Of one that is gone it says so.
    fn index(&self, slot: u32) -> &State {
        let slot = self.shared.slot(slot);
        let held = slot.map_or(ptr::null_mut(), |slot| slot.held.load(Ordering::Relaxed));
        if held.is_null() {
            return &GONE;
        }
        // SAFETY: only this `Units` takes units out or writes their states, and it is borrowed.
        unsafe { &(*held).state }
    }
}

impl IndexMut<u32> for Units {
    fn index_mut(&mut self, slot: u32) -> &mut State {
        let slot = self.shared.slot(slot);
        let held = slot.map_or(ptr::null_mut(), |slot| slot.held.load(Ordering::Relaxed));
        assert!(!held.is_null(), "a slot without a unit has a state");
        // SAFETY: only this `Units` knows of the state, and it is borrowed mutably. Others have references to the unit beside it alone.
        unsafe { &mut (*held).state }
    }
}

/// The units, for a vCPU that is in one.
pub(crate) struct Left(Arc<Shared>);

impl Left {
    /// How many units a slot has had, as [`Units::generation`] says it.
    pub(crate) fn generation(&self, slot: u32) -> u32 {
        step();
        let slot = self.0.slot(slot);
        slot.map_or(0, |slot| slot.generation.load(Ordering::Acquire))
    }

    /// What the code at a host address was made from. `None` if that is in no unit's own code.
    ///
    /// # Safety
    ///
    /// If `host` is in a code area, it is in a unit whose memory nobody frees before this returns.
    pub(crate) unsafe fn origin(&self, host: u64) -> Option<Origin> {
        // SAFETY: the caller's word.
        let (slot, unit, inside) = unsafe { self.0.at(host) }?;
        let notes = unit.notes();
        self.0.origin(slot, unit, &notes, notes.row(inside)?)
    }

    /// The name of the unit that has a host address now, as [`Units::whose`] says it.
    #[cfg(feature = "checks")]
    pub(crate) fn named(&self, host: u64) -> Option<UnitId> {
        let slot = self.0.areas.iter().find_map(|area| {
            let at = u32::try_from(host.checked_sub(area.area.run(0))?).ok()?;
            (at < area.area.len()).then(|| area.slot(at))?
        })?;
        let generation = self.generation(slot);
        Some(UnitId { slot, generation })
    }

    /// Whether the code there is a region's.
    ///
    /// # Safety
    ///
    /// As for [`Left::origin`].
    pub(crate) unsafe fn is_region(&self, host: u64) -> bool {
        // SAFETY: the caller's word.
        let at = unsafe { self.0.at(host) };
        at.is_some_and(|(_, unit, _)| unit.notes().trail.is_region())
    }

    /// The unit of a slot.
    ///
    /// # Safety
    ///
    /// Nobody frees it while the reference is there.
    pub(crate) unsafe fn unit(&self, slot: u32) -> Option<&Placed> {
        // SAFETY: the caller's word.
        unsafe { self.0.slot(slot)?.unit() }
    }

    /// The unit that a host address is in: its slot, the level, where in the area it begins, and how far into it that is.
    ///
    /// # Safety
    ///
    /// As for [`Left::origin`].
    pub(crate) unsafe fn place(&self, host: u64) -> Option<(u32, usize, u32, u32)> {
        // SAFETY: the caller's word.
        let (slot, unit, inside) = unsafe { self.0.at(host) }?;
        Some((slot, level(unit.ctx), unit.at, inside))
    }

    /// The page now of a word of a unit that [`Left::origin`] once named, and its address. `None`: the unit is another by now, or
    /// may be.
    ///
    /// # Safety
    ///
    /// As for [`Left::origin`] and that address.
    pub(crate) unsafe fn still(&self, unit: UnitId, word: u32) -> Option<(Key, u64)> {
        let slot = self.0.slot(unit.slot)?;
        if slot.generation.load(Ordering::Relaxed) != unit.generation {
            return None;
        }
        // SAFETY: by its generation it is the unit that has the address, and so the caller's.
        let placed = unsafe { slot.unit() }?;
        Some(placed.place_of(word))
    }

    /// The first byte of the unit's code.
    ///
    /// # Safety
    ///
    /// As for [`Left::origin`].
    pub(crate) unsafe fn front(&self, host: u64) -> Option<u64> {
        // SAFETY: the caller's word.
        unsafe { self.0.at(host) }.map(|(_, _, inside)| host - u64::from(inside))
    }

    /// The row in which a vCPU may go on with a word of the page, if the unit that is entered at `host` with an earlier one goes there.
    ///
    /// # Safety
    ///
    /// As for [`Left::origin`].
    pub(crate) unsafe fn way_in(&self, host: u64, word: u32) -> Option<Origin> {
        // SAFETY: the caller's word.
        let (slot, unit, inside) = unsafe { self.0.at(host) }?;
        let notes = unit.notes();
        let row = notes.mapped(notes.side.way_in(inside, word)?)?;
        self.0.origin(slot, unit, &notes, row)
    }

    /// The same if the row may be anywhere in the unit.
    ///
    /// # Safety
    ///
    /// As for [`Left::origin`].
    pub(crate) unsafe fn way_in_any(&self, host: u64, word: u32) -> Option<Origin> {
        // SAFETY: the caller's word.
        let (slot, unit, _) = unsafe { self.0.at(host) }?;
        let notes = unit.notes();
        let row = notes.mapped(notes.side.way_in_any(word)?)?;
        self.0.origin(slot, unit, &notes, row)
    }

    /// The row behind that of `origin`.
    ///
    /// # Safety
    ///
    /// As for [`Left::origin`] and the address of `origin`.
    pub(crate) unsafe fn behind(&self, origin: &Origin) -> Option<Origin> {
        // SAFETY: the caller's word.
        let (slot, unit, inside) = unsafe { self.0.at(origin.start) }?;
        let notes = unit.notes();
        self.0.origin(slot, unit, &notes, notes.row_behind(inside)?)
    }

    /// The unit of an exit whose data is at a place in a level's area.
    ///
    /// # Safety
    ///
    /// The unit's memory is not freed as long as the reference is there.
    pub(crate) unsafe fn whose_exit(&self, level: usize, at: u32) -> Option<&Placed> {
        // SAFETY: the caller's word.
        Some(unsafe { self.0.whose_exit(level, at) }?.1)
    }

    /// The code of an address, if a vCPU went there lately and its page is awake. `may` says of its page's number whether
    /// this one may enter it.
    ///
    /// # Safety
    ///
    /// The calling vCPU is not away.
    pub(crate) unsafe fn known(
        &self,
        ctx: Ctx,
        pc: u64,
        may: impl Fn(Option<u32>) -> bool,
    ) -> Option<Found> {
        let known = &self.0.known;
        let entry = known.get(ctx, pc);
        if entry.pc != pc || entry.host == 0 {
            return None;
        }
        // SAFETY: the entry was there, so whoever drops the unit waits for this vCPU to be quiet after that.
        let (slot, unit, _) = unsafe { self.0.at(entry.host) }?;
        // Another context may share the place.
        let its = self.0.slot(slot)?;
        if unit.ctx != ctx || !may(its.run()) {
            return None;
        }
        step();
        let generation = its.generation.load(Ordering::Acquire);
        // As long as it is there the generation is that of what is awake. Otherwise it may be a later one.
        (known.get(ctx, pc) == entry).then_some(Found {
            unit: UnitId { slot, generation },
            pc,
            host: entry.host,
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    /// Pieces of all lengths come one in the place of others or of parts of them. Those that are whole are found from everywhere in them.
    #[test]
    fn each_place_of_a_piece_finds_its_unit() {
        const LEN: u32 = 1 << 20;
        let mut memory = std::vec![0_u128; LEN as usize / 16 + 4];
        let from = memory.as_mut_ptr().cast::<u8>();
        let from = NonNull::new(from.wrapping_add(from.align_offset(64))).unwrap();
        // SAFETY: the vector is longer by that, outlives the area, and is written by nothing else.
        let area = unsafe { Area::new(from, 1 << 30, LEN as usize) }.unwrap();
        let grains = Grains::new(&area);
        assert_eq!(grains.slot(LEN / 2), None);
        let mut whole: Vec<(Range<u32>, u32)> = std::vec![];
        let mut state = 1_u64;
        let mut chance = || {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (state >> 33) as u32
        };
        for turn in 0..4000 {
            // From one grain up to 128 KiB.
            let most = GRAIN << (chance() % 12);
            let len = Guesses::LEN + chance() % most;
            let start = chance() % ((LEN - len) / GRAIN) * GRAIN;
            let slot = turn * 2_097 % MOST_SLOTS;
            grains.begin(start..start + len, slot, turn % 3 == 0);
            let end = (start + len).next_multiple_of(GRAIN);
            whole.retain(|(its, _)| its.end <= start || end <= its.start);
            whole.push((start..end, slot));
            for _ in 0..20 {
                let (its, slot) = &whole[chance() as usize % whole.len()];
                let at = its.start + chance() % its.len() as u32;
                assert_eq!(grains.slot(at), Some(*slot), "{at:#x} in {its:x?}");
            }
        }
    }

    #[test]
    fn several_that_need_a_chunk_at_once_get_the_same_one() {
        for _ in 0..200 {
            let chunked = Chunked::new(1 << 20, || AtomicU32::new(0));
            let taken: usize = std::thread::scope(|scope| {
                let threads = [(); 4].map(|()| {
                    scope.spawn(|| {
                        let took = chunked.make(7);
                        chunked.get(7).unwrap().fetch_add(1, Ordering::Relaxed);
                        took
                    })
                });
                threads.map(|thread| thread.join().unwrap()).iter().sum()
            });
            assert_eq!(taken, CHUNK);
            assert_eq!(chunked.get(7).unwrap().load(Ordering::Relaxed), 4);
        }
    }
}
