//! Which ways the conditional branches of pages take is asked while a vCPU has nothing to do, and [kept](cache::store::Kept::profiled) in
//! the translation file with the page, for whoever makes something of its code: in this start or a later one.
//!
//! A page's units say it by [stops](Cache::stop_at_ways). They get them at one time, and at a later one somebody looks what has become of
//! them. So it is asked of code that runs again, and what runs once pays nothing.
//!
//! The pages have their turn, and only so many get stops [at a time](AT_ONCE): a vCPU that goes round in known code comes to all the new
//! ones within milliseconds, and each costs it 200 to 400 ns. With all of half a million at once a desktop was late with a whole picture.
//! Once all have had their turn it begins again, after longer and longer pauses, and pages of which nothing was new
//! [rest](cache::Rests) for some turns. A machine that is busy, or off soon, never gets to the end of one, so each
//! [begins at another page](cache::Round).
//!
//! With what is new of a page its quick units in the file are made [once more](runtime::renew), so that what never runs is out of the way
//! at the next start. Those of this run stay as they are.
//!
//! None of it is needed, so it stands back where the heap is nearly full. An allocation that fails ends the monitor.
//!
//! It is all on the stack of [`idle`], which [breathes](idle::breathe) in front of whatever takes long, with no lock held.
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use by_hand::Translator;
#[cfg(doc)]
use cache::Cache;
use cache::store::{PageDigest, Profile};
use cache::{Key, Rests, Round};
use runtime::renew::{Page, Renewed, is_worth, renew};
use unit::Words;
use unit::notes::Notes;

use crate::{guest, hearing, host, idle, log, start, store, x86};

/// So many seconds after the start the first pages get stops, and so long they have them at least.
const FIRST: u64 = 2;
/// The pause at most once all pages had their turn. Each time it is twice as long.
const MOST: u64 = 1024;
/// No more pages get stops while there are so many: they take some 5 MiB.
const STOPS: usize = 1 << 20;
/// So many new ones at a time, and so often: one or two milliseconds of a picture for a vCPU that comes to all of them.
const AT_ONCE: usize = 5000;
const TIMES_A_SECOND: u64 = 60;

/// So many times a page's units are asked for again while they come from the disk, a millisecond apart. A vCPU that waits for code asks for
/// a third of one at most, and a disk that others use may take longer.
const TIMES: u32 = 50;

/// From when on pages are to be looked at. Never, if there is no translation file.
static DUE: AtomicU64 = AtomicU64::new(NEVER);
const NEVER: u64 = u64::MAX;

/// What this works with, kept from one time to the next.
struct Own {
    /// Made when it is first needed.
    translator: Option<Translator>,
    words: Vec<u32>,
    tagged: Vec<u16>,
    /// The pages that have stops, and since when.
    stopped: VecDeque<(Key, u64)>,
    turn: Round,
    rests: Rests,
    /// In seconds.
    pause: u64,
}
struct Place(UnsafeCell<Own>);
// SAFETY: only the work uses it, which one vCPU does at a time.
unsafe impl Sync for Place {}
static OWN: Place = Place(UnsafeCell::new(Own {
    translator: None,
    words: Vec::new(),
    tagged: Vec::new(),
    stopped: VecDeque::new(),
    turn: Round::new(),
    rests: Rests::new(),
    pause: FIRST,
}));

/// There is a translation file, so from now on there is something to do.
pub(crate) fn begin() {
    DUE.store(x86::rdtsc() + FIRST * start::boot().tsc_hz, Relaxed);
}

/// Whether pages are to be looked at now.
pub(crate) fn is_due() -> bool {
    let due = DUE.load(Relaxed);
    due != NEVER && x86::rdtsc() >= due
}

/// Looks at the pages that have had stops for long enough, and then a few others get some. The work's alone.
pub(crate) fn go_over() {
    // SAFETY: one vCPU at a time does the work, goes on with it only where it was, and calls this nowhere in it.
    let own = unsafe { &mut *OWN.0.get() };
    let (from, second) = (x86::rdtsc(), start::boot().tsc_hz);
    while let Some(&(key, since)) = own.stopped.front()
        && since + FIRST * second <= from
    {
        own.stopped.pop_front();
        idle::breathe();
        own.look_at(&key);
        host::cache().go_by(&key, &mut idle::breathe);
    }
    let looked = x86::rdtsc();
    let took = SINCE.took.fetch_add(looked - from, Relaxed) + looked - from;
    if own.stopped.is_empty() || took > second {
        tell();
    }
    let is_over = own.stop_at_others();
    let now = x86::rdtsc();
    SINCE.took.fetch_add(now - looked, Relaxed);
    let due = match own.stopped.front() {
        // The last ones keep their stops until the next turn.
        _ if is_over => {
            own.rests.next_turn();
            own.pause = (2 * own.pause).min(MOST);
            now + own.pause * second
        }
        Some(&(_, since)) if host::cache().stops() >= STOPS => since + FIRST * second,
        _ => now + second / TIMES_A_SECOND,
    };
    DUE.store(due, Relaxed);
}

/// What came of the pages that were looked at since it was told last.
struct Since {
    /// In cycles.
    took: AtomicU64,
    looked: AtomicU64,
    /// Of so many more is known now.
    new: AtomicU64,
    /// Of these nothing was known before.
    first: AtomicU64,
    anew: AtomicU64,
    /// So many pages are said to have no units in the file, though some of theirs have said this.
    none: AtomicU64,
    /// Nothing is known of what these said, as there was no room for their units, or as the old ones came too late.
    full: AtomicU64,
    late: AtomicU64,
}
static SINCE: Since = Since {
    took: AtomicU64::new(0),
    looked: AtomicU64::new(0),
    new: AtomicU64::new(0),
    first: AtomicU64::new(0),
    anew: AtomicU64::new(0),
    none: AtomicU64::new(0),
    full: AtomicU64::new(0),
    late: AtomicU64::new(0),
};

/// Counts a page that said something new.
fn came(what: Renewed, is_first: bool) {
    let add = |to: &AtomicU64, is: bool| to.fetch_add(is.into(), Relaxed);
    let (is_full, is_late) = (what == Renewed::Full, what == Renewed::Late);
    let is_known = !is_full && !is_late;
    add(&SINCE.new, is_known);
    add(&SINCE.first, is_known && is_first);
    add(&SINCE.anew, matches!(what, Renewed::Units(_)));
    add(&SINCE.none, what == Renewed::None);
    add(&SINCE.full, is_full);
    add(&SINCE.late, is_late);
}

/// Tells it: once all with stops have been looked at, or that has taken a second, and when the machine ends, as that may come earlier and what is known
/// by then is in the file.
pub(crate) fn tell() {
    let Since {
        looked,
        new,
        first,
        anew,
        none,
        full,
        late,
        ..
    } = &SINCE;
    let all = [looked, new, first, anew, none, full, late];
    let [looked, new, first, anew, none, full, late] = all.map(|of| of.swap(0, Relaxed));
    let took = SINCE.took.swap(0, Relaxed);
    if new + full + late != 0 {
        log::log!(
            "monitor: more is known of how {new} of {looked} pages run, {first} for the first time, units of {anew} made anew, {none} have none to make anew, no room for {full}, {late} came too late, in {} ms, until {} ms after the start; vCPUs have come to {} stops",
            took * 1000 / start::boot().tsc_hz,
            hearing::since_start(),
            host::cache().stops_passed()
        );
    }
}

impl Own {
    /// Pages get stops until that is enough for now. True if that was the last page, or the heap has no room for this.
    fn stop_at_others(&mut self) -> bool {
        let most = STOPS.min(host::cache().stops() + AT_ONCE);
        while host::cache().stops() < most {
            idle::breathe();
            if !store::has_room_to_spare() {
                return true;
            }
            let Some(key) = host::cache().next_in_turn(&mut self.turn, x86::rdtsc()) else {
                return true;
            };
            if self.rests.is_due(&key) {
                self.stop(&key);
            }
        }
        false
    }

    fn stop(&mut self, key: &Key) {
        // One that isn't in the list would have its stops for good.
        if self.stopped.try_reserve(1).is_err() {
            return;
        }
        let words = guest::words(key, &mut self.words);
        let Some((_, known)) = known(key, words) else {
            return;
        };
        let [on, jumped] = &known.all_ways(words);
        if host::cache().stop_at_ways(key, words, [on, jumped], &mut idle::breathe) {
            self.stopped.push_back((*key, x86::rdtsc()));
        }
    }

    /// Keeps what they say, and makes the units of the page anew by that where it is worth it. All that is known of its ways now. `None`: the
    /// page has gone, or the heap has no room for this.
    fn look_at(&mut self, key: &Key) -> Option<[Words; 2]> {
        if !store::has_room_to_spare() {
            return None;
        }
        SINCE.looked.fetch_add(1, Relaxed);
        let words = guest::words(key, &mut self.words);
        let (digest, mut notes) = known(key, words)?;
        let (cache, kept, before) = (host::cache(), host::kept(), notes.known());
        let is_new = cache.ways(key, words, &mut notes, &mut idle::breathe);
        self.rests.looked(key, is_new);
        let ways = notes.all_ways(words);
        if !is_new {
            return Some(ways);
        }
        idle::breathe();
        let what = if is_worth(before, notes.known()) {
            cache.tagged(key.frame, &mut self.tagged);
            let mut splits = Words::NONE;
            cache.splits(key.frame, &mut splits);
            let page = Page {
                words,
                va_page: key.va_page,
                ctx: key.ctx,
                tagged: &self.tagged,
                splits: &splits,
                ways: &ways,
            };
            let translator = self.translator.get_or_insert_with(host::translator);
            // A page that has gone gets these when it comes back, and the checks have to know what they were made with.
            #[cfg(feature = "checks")]
            let translator = &mut crate::checks::again::Twice(translator);
            let mut times = 0;
            loop {
                let what = renew(kept, digest, &page, translator, &mut idle::breathe);
                if what != Renewed::Late || times == TIMES {
                    break what;
                }
                // In a later start each page's units come from the disk now, and the first question may be too early.
                times += 1;
                let until = x86::rdtsc() + start::boot().tsc_hz / 1000;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "for a millisecond, and it breathes"
                )]
                while x86::rdtsc() < until {
                    core::hint::spin_loop();
                    idle::breathe();
                }
            }
        } else {
            Renewed::Same
        };
        // While the units can't be made anew it stays new: nobody would make them once it is known.
        if !matches!(what, Renewed::Full | Renewed::Late)
            && let Some(profile) = Profile::new(&notes.encode())
        {
            kept.profiled(digest, key.ctx, &profile);
        }
        came(what, before == 0);
        Some(ways)
    }
}

/// The digest of a page, and what was known of how its code runs. `None`: it has gone.
pub(crate) fn known(key: &Key, words: &[u32]) -> Option<(PageDigest, Notes)> {
    let digest = host::cache().digest(key)?;
    let known = host::kept().profile(digest, key.ctx);
    let known = known.and_then(|known| Notes::decode(known.bytes(), words));
    Some((digest, known.unwrap_or_else(|| Notes::new(words))))
}
