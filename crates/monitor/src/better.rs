//! Better code for the ways through the ARM system's pages that are taken most, made while a vCPU has nothing to do.
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

use crate::hot::{self, Fate};
use crate::path::{self, Code};
use crate::{code, follow, guest, host, idle, log, shares, start, store, x86};
use cache::{Image, Key};
use runtime::PAGE_WORDS;

/// Between two goes of a way.
pub(crate) const BREAK: u16 = u16::MAX;
const _: () = assert!(cache::REGION_PAGES * PAGE_WORDS <= BREAK as usize);

/// Where hot code goes: the words that one comes to, by number, 4,096 for each page.
pub(crate) struct Way {
    /// When the page that it begins in became hot.
    pub(crate) since: u64,
    pub(crate) pages: Vec<Key>,
    /// The word of the first page where vCPUs come in.
    pub(crate) door: u16,
    /// Whether a vCPU that comes there goes on in the middle of a unit. Then the page's units are to end there first, if there is anything to
    /// win.
    pub(crate) is_inner: bool,
    /// Which words of these pages are linked to which.
    pub(crate) leads: BTreeSet<(u16, u16)>,
    /// With a [`BREAK`] behind each go.
    pub(crate) words: Vec<u16>,
}

/// Whether the heap has room for the work: 20 KiB for each page that the walks go through, and what [`has_room_for`] a path of 2,000 steps.
pub(crate) fn has_room() -> bool {
    const NEEDS: u64 = 8 << 20;
    !HAS_ENDED.load(Relaxed) && store::leaves(NEEDS)
}

/// Whether any is made, and whether samples are taken at all. Never: what is left of it here goes.
pub(crate) const IS_ON: bool = false;
/// The same, for the memory that this monitor has.
pub(crate) fn is_on() -> bool {
    IS_ON && HAS_MEMORY.load(Relaxed)
}
static HAS_MEMORY: AtomicBool = AtomicBool::new(false);
static HAS_ENDED: AtomicBool = AtomicBool::new(false);
/// There was none for some path: no second version is made from here on. Those that are there stay.
pub(crate) fn end() {
    HAS_MEMORY.store(false, Relaxed);
    HAS_ENDED.store(true, Relaxed);
    log::log!("better: none any more, as the heap has no memory for it");
}
/// Before any vCPU runs ARM code: the heap has so many bytes behind the page tables.
pub(crate) fn begin(rest: u64) {
    HAS_MEMORY.store(shares::has_better(rest), Relaxed);
}
/// The optimizer, its settings and the CPU's features, as one number: another one may make something of what this one can't.
pub(crate) static MADE_BY: AtomicU64 = AtomicU64::new(0);
/// Whether all that runs at all is to run in better code as soon as can be. Nothing asks for that any more.
pub(crate) const IS_FORCED: bool = false;
/// Whether the log has what became of all samples and ways.
pub(crate) const TELLS: bool = cfg!(feature = "counts");

/// What was made and what runs in it, for the log.
pub(crate) struct Told {
    /// Samples in better code and in the quick one.
    pub(crate) inside: AtomicU64,
    pub(crate) inside_el1: AtomicU64,
    pub(crate) quick: AtomicU64,
    /// The time that vCPUs without work have given.
    pub(crate) idle: AtomicU64,
    made: AtomicU64,
    ways: AtomicU64,
    no_loop: AtomicU64,
    known: AtomicU64,
    split: AtomicU64,
    refused: AtomicU64,
    /// Of these, those that were known to be.
    spared: AtomicU64,
    changed: AtomicU64,
    not_placed: AtomicU64,
    /// Of these, those that were placed later.
    later: AtomicU64,
    /// How often a region had to be looked at once more, as something was dropped meanwhile.
    overtaken: AtomicU64,
    /// The most that the cache took to place a region or to split a page, which holds its lock.
    longest: AtomicU64,
    next: AtomicU64,
}
pub(crate) static TOLD: Told = Told {
    inside: AtomicU64::new(0),
    inside_el1: AtomicU64::new(0),
    quick: AtomicU64::new(0),
    idle: AtomicU64::new(0),
    made: AtomicU64::new(0),
    ways: AtomicU64::new(0),
    no_loop: AtomicU64::new(0),
    known: AtomicU64::new(0),
    split: AtomicU64::new(0),
    refused: AtomicU64::new(0),
    spared: AtomicU64::new(0),
    changed: AtomicU64::new(0),
    not_placed: AtomicU64::new(0),
    later: AtomicU64::new(0),
    overtaken: AtomicU64::new(0),
    longest: AtomicU64::new(0),
    next: AtomicU64::new(0),
};

/// Counts how a vCPU left a region, where that can be told by the place: `rip` is 0 where [`way::enter`](crate::way::enter) knows none. The last of the three: anything but an interrupt and a fault.
///
/// # Safety
/// That of [`cache::Cache::origin`].
#[cfg(feature = "checks")]
pub(crate) unsafe fn found(left: &runtime::Left, rip: u64) {
    // SAFETY: the caller's word.
    let origin = unsafe { host::cache().origin(rip) };
    if origin.is_some_and(|origin| origin.region.is_some()) {
        let how = match left {
            runtime::Left::Interrupted => 0,
            runtime::Left::Fault(..) => 1,
            _ => 2,
        };
        LEFT[how].fetch_add(1, Relaxed);
    }
}
static LEFT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Says at the end what there was, for a test that is to have run in regions.
pub(crate) fn tell_all() {
    if IS_FORCED {
        hot::tell_then();
        let [interrupts, faults, others] = LEFT.each_ref().map(|count| count.load(Relaxed));
        log::log!(
            "regions: in all {} made of {} ways, left by {interrupts} interrupts, {faults} faults and {others} others",
            TOLD.made.load(Relaxed),
            TOLD.ways.load(Relaxed)
        );
        let of = |what: &AtomicU64| what.load(Relaxed);
        log::log!(
            "regions: of the other ways {} had no loop, {} one already, {} were refused, {} of these as before, {} changed, {} not placed, {} of these later, {} overtaken; the cache took up to {} us; samples {} inside, {} in quick code; {} ms idle",
            of(&TOLD.no_loop),
            of(&TOLD.known),
            of(&TOLD.refused),
            of(&TOLD.spared),
            of(&TOLD.changed),
            of(&TOLD.not_placed),
            of(&TOLD.later),
            of(&TOLD.overtaken),
            of(&TOLD.longest) / (start::boot().tsc_hz / 1_000_000),
            of(&TOLD.inside),
            of(&TOLD.quick),
            of(&TOLD.idle) / (start::boot().tsc_hz / 1000)
        );
    }
}

/// Paths through more pages than a region has.
static TOO_WIDE: AtomicU32 = AtomicU32::new(0);

/// Says every 5 s what there is.
pub(crate) fn tell(now: u64, second: u64) {
    let next = TOLD.next.load(Relaxed);
    let is_first = now >= next
        && (TOLD.next)
            .compare_exchange(next, now + 5 * second, Relaxed, Relaxed)
            .is_ok();
    if !TELLS || !is_first {
        return;
    }
    let of = |what: &AtomicU64| what.load(Relaxed);
    log::log!(
        "regions: at {} ms: samples inside {}, in quick code {}, of these {} lost; ways {}: made {}, no loop {}, had one {}, split {}, refused {}, {} of these as before, changed {}, not placed {}, {} of these later, {} overtaken; the cache took up to {} us; {} ms of idle vCPUs",
        now / (second / 1000),
        of(&TOLD.inside),
        of(&TOLD.quick),
        hot::lost(),
        of(&TOLD.ways),
        of(&TOLD.made),
        of(&TOLD.no_loop),
        of(&TOLD.known),
        of(&TOLD.split),
        of(&TOLD.refused),
        of(&TOLD.spared),
        of(&TOLD.changed),
        of(&TOLD.not_placed),
        of(&TOLD.later),
        of(&TOLD.overtaken),
        of(&TOLD.longest) / (second / 1_000_000),
        of(&TOLD.idle) / (second / 1000)
    );
}

/// Makes a better unit of a way, and puts it in place, if there is anything to win.
pub(crate) fn make(way: Way) -> Fate {
    let count = |what: &AtomicU64| _ = what.fetch_add(1, Relaxed);
    count(&TOLD.ways);
    let Way {
        since,
        pages,
        door,
        is_inner,
        leads,
        words,
    } = way;
    let mut all = Vec::new();
    copy(&pages, &mut all);
    let at: Vec<u64> = pages.iter().map(|key| key.va_page).collect();
    let is_start = |word: u16| {
        let (page, word) = (
            usize::from(word) / PAGE_WORDS,
            usize::from(word) % PAGE_WORDS,
        );
        let key = pages.get(page);
        is_inner && page == 0 && word == usize::from(door)
            || key.is_some_and(|key| host::cache().is_start(key, word as u32))
    };
    let code = Code {
        words: &all,
        pages: &at,
        is_start: &is_start,
        is_led: &|from, to| is_inner && to == door || leads.contains(&(from, to)),
        must_pay: !IS_FORCED,
    };
    idle::breathe();
    if cfg!(feature = "counts") {
        tell_way("way", &pages, &all, &words);
    }
    let around = path::of(&words, BREAK, door, &code);
    let mut fate = match around {
        Ok(path) => place(&pages, path, true, since, is_inner),
        Err(path::No::Loop) => Fate::NoLoop,
        Err(path::No::Door) => Fate::OneUnit,
    };
    // It goes round nothing, or nothing is won by staying in that, or the loop has its region: then it may pay to go straight on, through
    // calls or as far as that.
    if matches!(
        fate,
        Fate::NoLoop | Fate::OneUnit | Fate::Slower | Fate::Known
    ) {
        idle::breathe();
        if let Some((path, loops)) = path::straight(&words, BREAK, door, &code) {
            fate = place(&pages, path, loops, since, is_inner);
        }
    }
    count(match fate {
        Fate::Beside => &TOLD.made,
        Fate::Known => &TOLD.known,
        Fate::NoLoop | Fate::OneUnit | Fate::ManyPages => &TOLD.no_loop,
        Fate::Changed => &TOLD.changed,
        Fate::Alone | Fate::Overtaken | Fate::NoRoom => &TOLD.not_placed,
        Fate::Split => &TOLD.split,
        _ => &TOLD.refused,
    });
    fate
}

/// Makes a better unit of a path through these pages, and puts it in place, or if `is_inner` has units end there first.
fn place(pages: &[Key], mut path: Vec<u16>, loops: bool, since: u64, is_inner: bool) -> Fate {
    let begun = x86::rdtsc();
    // The region begins with the page where it is entered, and has none that it doesn't come to.
    let pages: Vec<Key> = path::number_anew(&mut path)
        .into_iter()
        .map(|page| pages[page])
        .collect();
    if pages.len() > cache::REGION_PAGES {
        TOO_WIDE.fetch_add(1, Relaxed);
        return Fate::ManyPages;
    }
    let mut all = Vec::new();
    copy(&pages, &mut all);
    if cfg!(feature = "counts") {
        tell_way("path", &pages, &all, &path);
    }
    if host::cache().has_region(&pages[0], path[0].into()) {
        if is_inner {
            // Older units go past it.
            return split(&pages[0], path[0]);
        }
        return Fate::Known;
    }
    // SAFETY: as said there.
    let mut later = unsafe { &*LATER.0.get() }.iter().map(|its| &its.made);
    if later.any(|its| its.pages[0] == pages[0] && its.path[0] == path[0]) {
        return Fate::Alone;
    }
    let sign = path::sign(MADE_BY.load(Relaxed) ^ u64::from(loops), &path, &all);
    if follow::is_refused(&pages[0], sign) {
        TOLD.spared.fetch_add(1, Relaxed);
        return Fate::Slower;
    }
    let image = match improve(&all, &pages, &path, loops) {
        Ok(image) => image,
        Err(fate) => {
            // There was no room for it now, or it isn't made for these at all.
            if fate != Fate::NoRoom {
                follow::refuse(&pages[0], sign);
                hot::has_news(&pages[0]);
            }
            return fate;
        }
    };
    if is_inner {
        return split(&pages[0], path[0]);
    }
    let made = Made { pages, path, image };
    let fate = made.settle(since, begun);
    // SAFETY: as said there.
    let later = unsafe { &mut *LATER.0.get() };
    if fate == Fate::Alone && later.len() < WAITING {
        later.push(Later {
            made,
            since,
            at: x86::rdtsc() + start::boot().tsc_hz,
            tries: 0,
        });
    }
    fate
}

/// A region, and the path that it was made of.
struct Made {
    /// Its own first.
    pages: Vec<Key>,
    path: Vec<u16>,
    image: Image,
}

/// One that was [refused](cache::PlaceError::Alone), as some of its pages had no units then or were asleep. Hot code goes through all of them,
/// so they will be there soon, and to make another takes a millisecond or more.
struct Later {
    made: Made,
    since: u64,
    /// When it has its next turn, behind so many.
    at: u64,
    tries: u32,
}
/// So many, of some 20 KiB each.
const WAITING: usize = 64;
struct Waiting(UnsafeCell<Vec<Later>>);
// SAFETY: only the work uses it, which one vCPU does at a time and which goes on only where it was.
unsafe impl Sync for Waiting {}
static LATER: Waiting = Waiting(UnsafeCell::new(Vec::new()));

/// Tries once more to place one that is due. Whether there was one. The work's alone.
pub(crate) fn place_later() -> bool {
    /// Pauses of 1, 2, 4, 8 and 16 s.
    const TRIES: u32 = 5;
    // SAFETY: as said there.
    let later = unsafe { &mut *LATER.0.get() };
    let now = x86::rdtsc();
    let Some(at) = later.iter().position(|its| its.at <= now) else {
        return false;
    };
    let mut its = later.swap_remove(at);
    if host::cache().has_region(&its.made.pages[0], its.made.path[0].into()) {
        return true;
    }
    match its.made.settle(its.since, now) {
        Fate::Alone if its.tries + 1 < TRIES => {
            its.tries += 1;
            its.at = now + (start::boot().tsc_hz << its.tries);
            later.push(its);
        }
        Fate::Beside => _ = TOLD.later.fetch_add(1, Relaxed),
        _ => {}
    }
    true
}

/// When the first of them is due, if there are any. The work's alone.
pub(crate) fn due() -> Option<u64> {
    // SAFETY: as said there.
    unsafe { &*LATER.0.get() }.iter().map(|its| its.at).min()
}

/// Gives back their memory.
pub(crate) fn forget() {
    // SAFETY: as said there.
    unsafe { &mut *LATER.0.get() }.clear();
}

impl Made {
    /// Puts it in place, and into the file for the next start.
    fn settle(&self, since: u64, begun: u64) -> Fate {
        /// A drop may come in between, and a kernel that brings pages of code in makes many.
        const TIMES: usize = 4;
        let Made { pages, path, image } = self;
        let mut all = Vec::new();
        let mut placed = Err(cache::PlaceError::Overtaken);
        for _ in 0..TIMES {
            idle::breathe();
            // The words may have become others meanwhile. From this moment on the cache sees to that, so they are copied behind it.
            let now = host::cache().now();
            copy(pages, &mut all);
            if !image.is_of(&all) {
                return Fate::Changed;
            }
            let place = || timed(|| host::cache().place_region(pages, now, image, code::get()));
            placed = place();
            while matches!(placed, Err(cache::PlaceError::Later)) {
                idle::breathe();
                placed = place();
            }
            if !matches!(placed, Err(cache::PlaceError::Overtaken)) {
                break;
            }
            TOLD.overtaken.fetch_add(1, Relaxed);
        }
        let ms = |from: u64| x86::rdtsc().saturating_sub(from) / (start::boot().tsc_hz / 1000);
        if TELLS {
            log::log!(
                "better: {:x?} at {:x}, {} pages, path of {}: {placed:x?} {} ms after it was hot, made in {} ms, at {} ms, {} bytes of stack",
                pages[0],
                path[0],
                pages.len(),
                path.len(),
                ms(since),
                ms(begun),
                ms(0),
                idle::deepest()
            );
        }
        match placed {
            Ok(_) => {}
            Err(cache::PlaceError::Alone) => return Fate::Alone,
            Err(cache::PlaceError::Overtaken) => return Fate::Overtaken,
            Err(_) => return Fate::NoRoom,
        }
        hot::has_region(pages, path);
        // For the next start.
        let first = pages[0].va_page;
        let digests: Option<Vec<_>> = (pages.iter())
            .map(|key| {
                let by = key.va_page.wrapping_sub(first).cast_signed();
                Some((by, host::cache().digest(key)?))
            })
            .collect();
        if let Some(digests) = digests {
            host::kept().add_region(pages[0].ctx, &digests, image);
        }
        Fate::Beside
    }
}

/// Notes how long it took, if that was the longest.
fn timed<T>(act: impl FnOnce() -> T) -> T {
    let since = x86::rdtsc();
    let done = act();
    (TOLD.longest).fetch_max(x86::rdtsc().saturating_sub(since), Relaxed);
    done
}

/// Has the units of a page end in front of a word, in this start and in the file.
fn split(key: &Key, word: u16) -> Fate {
    // The file first, or a vCPU would have the old ones from there again.
    if let Some(digest) = host::cache().digest(key) {
        host::kept().outdate(digest, key.ctx, word.into());
    }
    if timed(|| host::cache().split_at(key, word)) {
        Fate::Split
    } else {
        Fate::Alone
    }
}

/// Writes a way or the path that is made of it to the log, all numbers but the lengths as hexadecimal ones: its pages, the ARM words that it
/// comes to by number, and then their numbers in order, `FIRST+COUNT` for those that follow one another.
fn tell_way(what: &str, pages: &[Key], code: &[u32], words: &[u16]) {
    const A_LINE: usize = 32;
    log::log!("{what}: pages {pages:x?}");
    let mut known: Vec<u16> = words.to_vec();
    known.sort_unstable();
    known.dedup();
    let known: Vec<(u16, u32)> = known
        .into_iter()
        .filter_map(|word| Some((word, *code.get(usize::from(word))?)))
        .collect();
    for some in known.chunks(A_LINE) {
        idle::breathe();
        log::log!("{what}: words {some:x?}");
    }
    let runs: Vec<&[u16]> = words.chunk_by(|a, b| *a != BREAK && a + 1 == *b).collect();
    for some in runs.chunks(A_LINE) {
        idle::breathe();
        let some: Vec<(u16, usize)> = some.iter().map(|run| (run[0], run.len())).collect();
        log::log!("{what}: runs {some:x?}");
    }
}

/// The words that these pages have now, one page after the other.
fn copy(pages: &[Key], to: &mut Vec<u32>) {
    to.clear();
    let mut one = Vec::new();
    for key in pages {
        idle::breathe();
        to.extend_from_slice(guest::words(key, &mut one));
    }
}

/// The optimizer is gone. Nobody comes here, as none [is on](IS_ON).
fn improve(_: &[u32], _: &[Key], _: &[u16], _: bool) -> Result<Image, Fate> {
    Err(Fate::OtherNo)
}
