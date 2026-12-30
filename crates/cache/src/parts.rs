//! How much code there is at which addresses, read without the cache's lock.
//!
//! Most `TLBI`s by address are for data. Under the lock, each would hold up every vCPU that has to find code just then, and
//! find nothing. So for each 32 MiB of addresses there is a count of the pages of code there, and of what was dropped there and
//! may still be run, and another one for each page, as a program has its data right beside its code. Where one of them is 0, nobody
//! can have found code, and there is nobody to wait for.
//!
//! **They are raised before the walk that lets anybody into the page.** A kernel writes its table, and then the count is read;
//! the walk comes after the count was raised. So one of the two sees the other: the count is there, or the walk is by the new
//! table. A larger mapping than a page is for pages that a `TLBI` doesn't name. Whoever finds one, and nobody had noted before
//! that there is any in these 32 MiB, notes it and walks once more. From then on the count for all of these says it alone.
//!
//! If the mapping is even larger, every `TLBI` takes the lock for as long as some vCPU may go by it. So [each notes](Wider) that for
//! itself: the firmware before a kernel mostly has blocks of 1 GiB, and nobody goes by them once the kernel has tables of its own.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::RangeInclusive;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};

use crate::moments::{Moment, Moments};
use crate::orders::{self, room, step};
use crate::placed::Chunked;
use crate::{Asked, Look, PAGE, Walks};

/// The bits of an address inside of one part.
pub(crate) const PART: u32 = 25;

/// Parts with one place count together. macOS has code in some hundred.
const PLACES: usize = 1 << 13;

/// A range of more parts than this isn't looked up.
const FEW: u64 = 8;
/// Nor by its pages one of more pages.
const FEW_PAGES: u64 = 64;

/// Pages with one place count together. There may be some ten thousand pages of code, many of them at the addresses of others.
const PAGES: usize = 1 << 17;

/// Beside the count of a part: some page of it was found by a mapping larger than a page.
const LARGER: u32 = 1 << 31;

#[derive(Clone)]
pub(crate) struct Parts(Arc<Counts>);

struct Counts {
    /// With [`LARGER`].
    parts: Box<[AtomicU32]>,
    pages: Chunked<AtomicU32>,
    /// What `pages` takes.
    bytes: AtomicUsize,
}

/// Whether a mapping is for more than a part, so that each vCPU [notes it](Wider) for itself. The order model's largest ones are for one
/// part, and count as such.
pub(crate) fn is_wide(bits: u32) -> bool {
    bits > PART - u32::from(orders::is_asked())
}

/// For each vCPU, whether it may go to code that it has found by a mapping of more than a part: [`NEVER`], [`STILL`], or until
/// all were quiet since a moment, as it had forgotten all such code by then.
pub(crate) struct Wider(Box<[AtomicU64]>);

const NEVER: u64 = 0;
const STILL: u64 = u64::MAX;

impl Wider {
    pub(crate) fn new(cpus: usize) -> Wider {
        Wider((0..cpus).map(|_| AtomicU64::new(NEVER)).collect())
    }

    pub(crate) fn has(&self, cpu: usize) -> bool {
        step();
        self.0[cpu].load(Ordering::SeqCst) == STILL
    }

    /// The vCPU goes by none any more, and a walk of its that is under way counts for nothing: the next one finds that it has to note
    /// this again.
    pub(crate) fn leave(&self, cpu: usize, moments: &Moments) {
        let Moment(at) = moments.next();
        step();
        self.0[cpu].store(at, Ordering::SeqCst);
    }

    /// Whether no vCPU goes by such a mapping, or is still in code that it found by one.
    fn have_none(&self, moments: &Moments) -> bool {
        self.0.iter().all(|its| {
            step();
            let at = its.load(Ordering::SeqCst);
            if at == NEVER {
                return true;
            }
            let has_left = at != STILL && moments.passed(Moment(at));
            if has_left {
                step();
                // For the next that asks. Or the vCPU has just noted another one, and walks once more now.
                let _: Result<_, _> =
                    its.compare_exchange(at, NEVER, Ordering::SeqCst, Ordering::Relaxed);
            }
            has_left
        })
    }
}

impl Default for Parts {
    fn default() -> Parts {
        Parts(Arc::new(Counts {
            parts: (0..room(PLACES)).map(|_| AtomicU32::new(0)).collect(),
            pages: Chunked::new(room(PAGES), || AtomicU32::new(0)),
            bytes: AtomicUsize::new(0),
        }))
    }
}

/// The place of a number among so many.
const fn place(of: u64, places: usize) -> u64 {
    of.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (u64::BITS - places.ilog2())
}

/// That of a page's address.
fn page(va: u64) -> u32 {
    place(va / PAGE, room(PAGES)) as u32
}

impl Parts {
    fn of(&self, part: u64) -> &AtomicU32 {
        &self.0.parts[place(part, self.0.parts.len()) as usize]
    }

    /// One more at this address, under the lock.
    pub(crate) fn add(&self, va: u64) {
        let made = self.0.pages.make(page(va));
        if made != 0 {
            self.0.bytes.fetch_add(made, Ordering::Relaxed);
        }
        for count in self.at(va) {
            step();
            count.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// One less, that nobody can be in any more.
    pub(crate) fn take(&self, va: u64) {
        for count in self.at(va) {
            step();
            let before = count.fetch_sub(1, Ordering::SeqCst);
            assert!(before & !LARGER != 0, "more code went than came");
        }
    }

    /// The bytes that it takes beside those that it always has.
    pub(crate) fn bytes(&self) -> usize {
        self.0.bytes.load(Ordering::Relaxed)
    }

    /// Both counts for an address, as far as there are.
    fn at(&self, va: u64) -> impl Iterator<Item = &AtomicU32> {
        [Some(self.of(va >> PART)), self.0.pages.get(page(va))]
            .into_iter()
            .flatten()
    }

    /// The count for the part that these pages are in.
    fn around(&self, pages: &[Asked]) -> &AtomicU32 {
        let va = pages.first().map_or(0, |page| page.key.va_page);
        self.of(va >> PART)
    }

    /// A vCPU's walk to some pages, by `look`. If it finds the first mapping of more than a page in a part, or its own first one of
    /// more than that, it is done again.
    fn walk(
        &self,
        wider: Option<&AtomicU64>,
        pages: &mut [Asked],
        mut look: impl FnMut(&mut [Asked]),
    ) {
        let part = |page: &Asked| page.key.va_page >> PART;
        let each = |one: &Asked, other: &Asked| part(one) == part(other);
        let is_noted = |pages: &[Asked]| self.around(pages).load(Ordering::SeqCst) & LARGER != 0;
        loop {
            step();
            // Before the walk: whoever sees it noted later than a `TLBI` that saw it was not walks by the new tables.
            let is_new_to = |its: &&AtomicU64| its.load(Ordering::SeqCst) != STILL;
            let wider = wider.filter(is_new_to);
            let mut parts = pages.chunk_by(each);
            // Nearly always there is one, and nothing in the list.
            let first = parts.next().is_none_or(is_noted);
            let others: Vec<bool> = parts.map(is_noted).collect();
            look(pages);
            let mut is_new = false;
            let known = [first].into_iter().chain(others);
            for (pages, was_noted) in pages.chunk_by(each).zip(known) {
                let found = pages.iter().filter_map(|page| page.found);
                let largest = found.map(|mapping| mapping.bits).max().unwrap_or(0);
                if is_wide(largest)
                    && let Some(its) = wider
                {
                    step();
                    its.store(STILL, Ordering::SeqCst);
                    is_new = true;
                } else if largest > PAGE.ilog2() && !is_wide(largest) && !was_noted {
                    step();
                    self.around(pages).fetch_or(LARGER, Ordering::SeqCst);
                    is_new = true;
                }
            }
            if !is_new {
                return;
            }
        }
    }

    /// Whether a `TLBI` for these addresses has nothing to do with code. The tables were written before.
    pub(crate) fn have_none(
        &self,
        va: &RangeInclusive<u64>,
        (wider, moments): (&Wider, &Moments),
    ) -> bool {
        let (first, last) = (va.start() >> PART, va.end() >> PART);
        if last.wrapping_sub(first) >= FEW {
            return false;
        }
        fence(Ordering::SeqCst);
        step();
        if !wider.have_none(moments) {
            return false;
        }
        let counts = (first..=last).map(|part| {
            step();
            self.of(part).load(Ordering::SeqCst)
        });
        let all = counts.fold(0, |all, count| all | count);
        if all & !LARGER == 0 {
            return true;
        }
        let (start, end) = (va.start() / PAGE, va.end() / PAGE);
        let is_zero = |count: &AtomicU32| {
            step();
            count.load(Ordering::SeqCst) == 0
        };
        all & LARGER == 0
            && end - start < FEW_PAGES
            && (start..=end).all(|at| self.0.pages.get(page(at * PAGE)).is_none_or(is_zero))
    }
}

/// A vCPU's tables, where each [walk](Parts::walk) sees to it that a `TLBI` knows of what it finds.
pub(crate) struct Counted<'a> {
    parts: &'a Parts,
    wider: Option<&'a AtomicU64>,
    walks: &'a mut dyn Walks,
}

impl<'a> Counted<'a> {
    /// Those of vCPU `cpu`. Without `wider` no `TLBI` asks for what is noted there.
    pub(crate) fn new(
        (parts, wider): (&'a Parts, Option<&'a Wider>),
        cpu: usize,
        walks: &'a mut dyn Walks,
    ) -> Counted<'a> {
        Counted {
            parts,
            wider: wider.map(|wider| &wider.0[cpu]),
            walks,
        }
    }
}

impl Walks for Counted<'_> {
    fn look(&mut self, pages: &mut [Asked]) {
        let look = |pages: &mut [Asked]| self.walks.look(pages);
        self.parts.walk(self.wider, pages, look);
    }

    fn compare(&mut self, looks: &mut [Look]) {
        // They say something of pages that were looked at before, and what they were found by is noted since then, for all vCPUs or, if it
        // is more than a part, for each. If this one goes by it in the end, it does so by a walk after its note, as others do.
        step();
        if let Some(its) = self.wider
            && looks.iter().any(|look| look.says.is_wide())
            && its.load(Ordering::SeqCst) != STILL
        {
            its.store(STILL, Ordering::SeqCst);
            step();
        }
        self.walks.compare(looks);
    }

    fn is_called(&mut self) -> bool {
        self.walks.is_called()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::lock::Line;
    use crate::tests::{Come, delay};

    /// On two real CPUs, as it is their store buffers that this is about. One writes an entry and then looks for code, and the
    /// other brings the first code there and then walks. Without the fence in `have_none`, x86 lets the look go before the write.
    #[test]
    fn a_tlbi_finds_the_first_code_or_who_brings_it_finds_the_new_entry() {
        for has_code_beside in [false, true] {
            find_the_other(has_code_beside);
        }
    }

    fn find_the_other(has_code_beside: bool) {
        const VA: RangeInclusive<u64> = 5 << PART..=5 << PART;
        let (parts, wider) = (Parts::default(), Wider::new(2));
        let moments = Moments::new(2);
        let has_none = || parts.have_none(&VA, (&wider, &moments));
        if has_code_beside {
            parts.add(VA.start() + PAGE);
        }
        // The entry, and another one beside it.
        let entries = Line([const { AtomicU64::new(0) }; 2]);
        let come = Come::default();
        let (had_none, is_last) = (AtomicBool::new(false), AtomicBool::new(false));
        let (mut rounds, mut missed) = (0, 0);
        let end = Instant::now() + Duration::from_millis(500);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for round in 1.. {
                    come.meet(0);
                    // It has the count at hand, and its write takes as long as another CPU has the entry's line.
                    core::hint::black_box(has_none());
                    come.meet(0);
                    delay(round);
                    // As the guest does, by a store like any other.
                    entries.0[0].store(round, Ordering::Relaxed);
                    had_none.store(has_none(), Ordering::Relaxed);
                    come.meet(0);
                    if is_last.load(Ordering::Relaxed) {
                        break;
                    }
                }
            });
            for round in 1.. {
                entries.0[1].store(round, Ordering::SeqCst);
                come.meet(1);
                is_last.store(Instant::now() > end, Ordering::Relaxed);
                come.meet(1);
                delay(round / 16);
                parts.add(*VA.start());
                let found = entries.0[0].load(Ordering::SeqCst);
                come.meet(1);
                missed += u64::from(had_none.load(Ordering::Relaxed) && found != round);
                parts.take(*VA.start());
                rounds = round;
                if is_last.load(Ordering::Relaxed) {
                    break;
                }
            }
        });
        assert_eq!(
            missed, 0,
            "of {rounds} times neither found the other, code beside: {has_code_beside}"
        );
    }
}
