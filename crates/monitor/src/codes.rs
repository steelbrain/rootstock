//! Which translated code a vCPU may run, and what a `TLBI` or other tables do to that.
//!
//! **No vCPU is given what its own walk didn't find.** The cache keeps for each vCPU, and for each space that it has been
//! in, which code it has found by a walk of its own (`cache::Cache::find`). A `TLBI` takes that back from those that it is
//! for, and nothing else: the code stays, and all that leads there.
//!
//! All that vCPUs share for it is in [`Shared`], and what is one vCPU's in [`Codes`]. The machine around them, with
//! the ARM tables to read and the other vCPUs to wait for, is [`Around`]: the monitor's own, or a test's that decides
//! in which order the vCPUs take their steps.
use alloc::collections::VecDeque;
use core::ops::RangeInclusive;
use core::sync::atomic::AtomicBool;
use core::sync::atomic::Ordering::SeqCst;

use cache::{Asked, Cache, Key, Lines, Look, Mapping, Moment, OfTable, Said, Sender};
use mmu::{Access, Fault, Half, Leaf, Op, Regime, Tables, Walker};
use runtime::{CodePage, PAGE_WORDS};
use state::Ready;
use unit::{Ctx, SpaceId};

use crate::lock::{Lock, step};
use crate::spaces::{Program, Spaces};

/// What the code cache itself sees as one page, in address bits.
const KNOWN: u32 = cache::PAGE.ilog2();

const ALL: RangeInclusive<u64> = 0..=u64::MAX;
/// The addresses of the half that programs have, and of the kernel's.
const LOW: RangeInclusive<u64> = 0..=(1 << 55) - 1;
const HIGH: RangeInclusive<u64> = 1 << 55..=u64::MAX;
/// What EL1 has found is not a program's: it is in no program's space.
const KERNEL: RangeInclusive<SpaceId> = SpaceId::GLOBAL..=SpaceId::GLOBAL;
/// Of what it has found by global mappings, EL0 for all programs.
const COMMON: RangeInclusive<SpaceId> = SpaceId::COMMON..=SpaceId::COMMON;
const EVERY: RangeInclusive<SpaceId> = SpaceId::own(0, 0)..=SpaceId::GLOBAL;

/// What all vCPUs share.
pub(crate) struct Shared {
    pub(crate) cache: Cache,
    spaces: Lock<Spaces>,
    /// Whether EL1 has ever run code from a page of the high half that is one ASID's.
    kernels_own: AtomicBool,
    meanings: Lock<Meanings>,
}

/// What vCPUs' registers have said lately of programs' tables, each with its number.
struct Meanings {
    all: VecDeque<(Regime, u64)>,
    next: u64,
}

impl Meanings {
    /// A kernel has one, or a few.
    const MOST: usize = 16;

    fn number(&mut self, meaning: Regime) -> u64 {
        if let Some(&(_, number)) = self.all.iter().find(|its| its.0 == meaning) {
            return number;
        }
        if self.all.len() == Meanings::MOST {
            self.all.pop_front();
        }
        self.next += 1;
        self.all.push_back((meaning, self.next));
        self.next
    }
}

/// ARM's tables, and when they were written.
pub(crate) trait Watched: Tables {
    /// A word for the 4 KiB around physical `at`, not 0 and not all ones: as long as it is the same, no CPU has written there. Whoever
    /// sees what one wrote, or did later, sees another word. `None`: nobody would know.
    fn unwritten(&self, at: u64) -> Option<u64>;
}

/// The machine around one vCPU.
pub(crate) trait Around {
    type Tables: Watched;
    /// Has `read` read ARM's tables, maybe more than once: all that it finds in the end was there at some time since it began. No
    /// `dsb` waits for it, so what is made of it has to be asked for again.
    ///
    /// What it finds before that may be anything, so it leaves nothing behind but what the next time overwrites, and what is true of the
    /// tables whenever somebody finds it.
    fn look<T>(&mut self, read: impl FnMut(&Self::Tables) -> T) -> T;
    /// One turn of a wait for that vCPU.
    fn pause_for(&mut self, cpu: usize);
    /// Whether that vCPU, which was interrupted by now, is known to run no more translated code before it has looked at
    /// what was dropped.
    /// `turns`: how often this wait has gone round so far.
    fn is_held(&self, cpu: usize, turns: u32) -> bool;
}

/// The mapping of a page of code, if this is one of it, and lets it be run.
fn found(leaf: &Leaf, key: &Key, regime: &Regime) -> Option<Mapping> {
    let el0 = !key.ctx.has(Ctx::EL1);
    let is_it = cache::frame(leaf.at(key.va_page), words(regime, leaf)) == key.frame
        && leaf.check(Access::Fetch, el0, false).is_ok();
    is_it.then_some(Mapping {
        global: leaf.allows.global,
        bits: leaf.bits,
    })
}

/// The words of the page of code that a mapping is, or that it is a part of.
pub(crate) fn words(regime: &Regime, leaf: &Leaf) -> usize {
    // With the MMU off, a walk speaks of 4 KiB only because nothing says more.
    if leaf.bits < KNOWN && regime.on {
        PAGE_WORDS / 4
    } else {
        PAGE_WORDS
    }
}

/// What one vCPU may run.
pub(crate) struct Codes {
    /// The vCPU's number.
    number: usize,
    /// The space it is in, as far as programs' code goes, and what for. EL1 may use other tables meanwhile: see
    /// [`Codes::space`].
    own: Option<(Program, SpaceId)>,
    /// EL1 has found code by the low half's tables, since they were last others.
    is_low: bool,
    /// The same of code in the high half that is for one ASID alone, since the vCPU had another ASID.
    is_own: bool,
    /// What its registers said last of programs' tables, and the [number](Meanings) of that.
    means: Option<(Regime, u64)>,
    /// The last drop of this vCPU from the code cache that no `dsb` has waited for.
    queued: Option<Moment>,
    /// The first so many are the lines that EL0's `ic ivau`s have named since these were [worked off](Codes::work_off).
    named: ([Lines; NAMED], usize),
}

/// In so many different 16 KiB of memory `ic ivau`s may name lines without one of them being worked off. A function has two at most.
const NAMED: usize = 4;

/// What the tables and the ASID of a regime are for.
pub(crate) fn program(regime: &Regime) -> Program {
    let table = if regime.on {
        regime.low.map_or(0, |half| half.table)
    } else {
        u64::MAX
    };
    (regime.asid, table)
}

/// Whether an address is in the half that programs have.
pub(crate) const fn is_low(va: u64) -> bool {
    va >> 55 & 1 == 0
}

impl Shared {
    pub(crate) fn new(cache: Cache) -> Shared {
        Shared {
            cache,
            spaces: Lock::new(Spaces::new()),
            kernels_own: AtomicBool::new(false),
            meanings: Lock::new(Meanings {
                all: VecDeque::new(),
                next: 0,
            }),
        }
    }

    /// Whether each `TLBI` of an ASID is one for the kernel's code in the high half too.
    #[cfg(all(target_os = "none", feature = "counts"))]
    pub(crate) fn has_kernels_own(&self) -> bool {
        self.kernels_own.load(SeqCst)
    }
}

impl Codes {
    /// Whether the marks of programs that it goes by are those of the regime's tables.
    pub(crate) fn is_in(&self, regime: &Regime) -> bool {
        self.own.is_some_and(|(own, _)| own == program(regime))
    }

    pub(crate) fn new(number: usize) -> Codes {
        Codes {
            number,
            own: None,
            is_low: false,
            is_own: false,
            means: None,
            queued: None,
            named: ([Lines::default(); NAMED], 0),
        }
    }

    /// The space of the vCPU, for whose programs' code it has the marks from now on. Unless `exact`, the last one will do.
    ///
    /// While EL1 runs no program's code, the last space is as good as its own. Kernels go
    /// through others: at a switch between programs, they load the new ASID and the new tables one after the
    /// other, with empty tables in between.
    pub(crate) fn space(&mut self, shared: &Shared, regime: &Regime, exact: bool) -> SpaceId {
        match self.own {
            Some((_, own)) if !exact => own,
            _ => self.go_to_own(shared, regime),
        }
    }

    /// Whether EL1 may be running code that is another one in another space.
    #[cfg(any(test, target_os = "none"))]
    pub(crate) const fn has_spaces_own(&self) -> bool {
        self.is_low || self.is_own
    }

    /// Whether EL1 has found code by the low half's tables as they are.
    #[cfg(feature = "checks")]
    pub(crate) const fn has_run_low(&self) -> bool {
        self.is_low
    }

    /// Whether it has found code in the high half that is for one ASID alone.
    #[cfg(test)]
    pub(crate) const fn has_own(&self) -> bool {
        self.is_own
    }

    /// The page of code at `at`, an address without a tag. `check` says whether it may be run.
    pub(crate) fn page(
        &mut self,
        regime: &Regime,
        around: &mut impl Around,
        (at, el0): (u64, bool),
        check: impl Fn(&Leaf) -> Result<(), Fault>,
    ) -> Result<CodePage, Fault> {
        let leaf = around.look(|tables| {
            let leaf = Walker::new(tables, regime).walk(at, el0)?;
            check(&leaf).map(|()| leaf)
        })?;
        if !el0 && is_low(at) {
            self.is_low = true;
        }
        let words = words(regime, &leaf);
        Ok(CodePage {
            words,
            frame: leaf.at(at) & !(words as u64 * 4 - 1),
        })
    }

    /// The number of what the registers say of a program's tables, wherever these are.
    fn means(&mut self, shared: &Shared, regime: &Regime) -> u64 {
        let nowhere = |half: Half| Half { table: 0, ..half };
        let meaning = Regime {
            low: regime.low.map(nowhere),
            high: regime.high.map(nowhere),
            asid: 0,
            ..*regime
        };
        if let Some((last, number)) = self.means
            && last == meaning
        {
            return number;
        }
        let number = shared.meanings.lock().number(meaning);
        self.means = Some((meaning, number));
        number
    }

    /// Looks whether the vCPU's tables lead to some pages of code now, and let it run them. The cache may hold any of its locks.
    pub(crate) fn look(
        &mut self,
        shared: &Shared,
        regime: &Regime,
        around: &mut impl Around,
        pages: &mut [Asked],
    ) {
        let means = self.means(shared, regime);
        around.look(|tables| {
            let mut walker = Walker::new(tables, regime);
            for page in pages.iter_mut() {
                let (key, el0) = (page.key, !page.key.ctx.has(Ctx::EL1));
                let walked = walker.walk_in_last(key.va_page, el0).ok();
                page.found = walked.and_then(|(leaf, _)| found(&leaf, &key, regime));
                // The word that says so, and not one that is read later.
                let entry = walked.and_then(|(_, entry)| entry);
                page.entry = entry.map(|(table, says)| Said {
                    table: table.packed(),
                    means,
                    at: table.index(key.va_page),
                    says,
                });
            }
        });
        // Before anybody gets a mark for them.
        let is_kernels_own = |page: &Asked| {
            let is_kernels = page.key.ctx.has(Ctx::EL1) && !is_low(page.key.va_page);
            is_kernels && page.found.is_some_and(|mapping| !mapping.global)
        };
        if pages.iter().any(is_kernels_own) {
            self.is_own = true;
            if !shared.kernels_own.load(SeqCst) {
                step();
                shared.kernels_own.store(true, SeqCst);
            }
        }
    }

    /// Whether the tables say the same now, of each where it is that table.
    pub(crate) fn compare(
        &mut self,
        shared: &Shared,
        regime: &Regime,
        around: &mut impl Around,
        looks: &mut [Look],
    ) {
        let means = self.means(shared, regime);
        around.look(|tables| {
            let mut walker = Walker::new(tables, regime);
            for Look { says, is_same } in looks.iter_mut() {
                // `None`: there is another table.
                let mut of = |its: &OfTable| {
                    let table = walker.last_table(its.va, says.user)?;
                    (table.packed() == its.table).then(|| {
                        let word = |at| tables.unwritten(table.place(at));
                        its.is_same(word, |at| table.entry(tables, at))
                    })
                };
                let is_so = says.means.is_none_or(|its| its == means);
                let mut all = is_so
                    .then(|| {
                        says.tables
                            .iter()
                            .try_fold(true, |all, its| Some(all & of(its)?))
                    })
                    .flatten();
                for (key, by) in &says.blocks {
                    if all == Some(true) {
                        let walked = walker.walk_in_last(key.va_page, says.user).ok();
                        all = Some(
                            walked.and_then(|(leaf, _)| found(&leaf, key, regime)) == Some(*by),
                        );
                    }
                }
                *is_same = all;
            }
        });
        // As a look at each page would have it. Whoever looked first has told all others.
        self.is_own |= looks
            .iter()
            .any(|Look { says, is_same }| !says.user && says.is_own && *is_same == Some(true));
    }

    /// Goes to the space of the tables that are used now, if it is not there.
    fn go_to_own(&mut self, shared: &Shared, regime: &Regime) -> SpaceId {
        let to = program(regime);
        if let Some((program, own)) = self.own
            && program == to
        {
            return own;
        }
        let spaces = &shared.spaces;
        let from = self.own.map(|(program, _)| program);
        let own = loop {
            let mut spaces_now = spaces.lock();
            if let Some(own) = spaces_now.go(from, to) {
                break own;
            }
            let oldest = spaces_now.oldest(to.0);
            drop(spaces_now);
            assert!(oldest.is_some(), "a vCPU is in every address space");
            let Some((space, ticket)) = oldest else {
                continue;
            };
            // No vCPU is in it, so nobody is to let go of anything before the number is given again.
            let _: Moment = shared.cache.forget(None, space..=space, ALL);
            spaces.lock().left(Some(space.asid()), ticket);
        };
        self.own = Some((to, own));
        shared.cache.go_to(self.number, own);
        own
    }

    /// The regime has changed. `ready` is what an ERET to EL0 goes on with. EL1 leaves the code that it is
    /// in, as it may not find it any more.
    pub(crate) fn follow(
        &mut self,
        shared: &Shared,
        (before, now): (&Regime, &Regime),
        ready: &mut Ready,
    ) {
        // Whatever says where EL0's code is, and where EL1's.
        let low = |regime: &Regime| Regime {
            high: None,
            ..*regime
        };
        let high = |regime: &Regime| Regime {
            low: None,
            asid: 0,
            ..*regime
        };
        // Another program is no reason to find what is global again, but all else that says what a table's entries mean is.
        let meaning = |regime: &Regime| Regime {
            low: regime.low.map(|half| Half { table: 0, ..half }),
            asid: 0,
            ..*regime
        };
        if meaning(before) != meaning(now) {
            self.forget(shared, COMMON, ALL);
        }
        if low(before) != low(now) {
            self.go_to_program(shared, before.asid != now.asid, ready);
        }
        if high(before) != high(now) {
            self.is_own = false;
            self.forget(shared, KERNEL, HIGH);
        }
    }

    /// Other tables are in use for the low half, or as it `has_another` ASID other pages of the same: a part of [`Codes::follow`], and all of it where
    /// the registers say the same but for TTBR0.
    pub(crate) fn go_to_program(&mut self, shared: &Shared, has_another: bool, ready: &mut Ready) {
        // EL0's return stack and lookup table are another program's now, and an ERET may go on with them
        // without asking for the space. This has it ask.
        *ready = Ready::NOT;
        if core::mem::take(&mut self.is_low) {
            self.forget(shared, KERNEL, LOW);
        }
        // No TLBI comes with another ASID, and the kernel's code that is one ASID's alone may be other code there.
        if has_another && core::mem::take(&mut self.is_own) {
            self.forget(shared, KERNEL, HIGH);
        }
    }

    /// This vCPU alone has to find what is at these addresses again before it runs it.
    fn forget(&self, shared: &Shared, spaces: RangeInclusive<SpaceId>, va: RangeInclusive<u64>) {
        let _: Moment = shared.cache.forget(Some(self.number), spaces, va);
    }

    /// Mappings were dropped, `all` vCPUs' or this one's: whoever wants to run the code that was reached by them has to find
    /// it by a walk again.
    ///
    /// Where all vCPUs are to do so, this one looks at once by the tables that it uses now, `regime`'s.
    pub(crate) fn unmap(
        &mut self,
        shared: &Shared,
        regime: &Regime,
        around: &mut impl Around,
        (op, all): (Op, bool),
        ready: &mut Ready,
    ) {
        let cache = &shared.cache;
        // An ASID's goes in all of its spaces: the kernel says nothing of tables. EL1 uses them all, one after the other.
        // Asked after each vCPU was made to forget the ASID's. One that has walked to such code before that, and noted it only
        // since, finds that it has to walk again, and then sees ARM's tables as they are now.
        let kernels = || {
            step();
            if shared.kernels_own.load(SeqCst) {
                ALL
            } else {
                LOW
            }
        };
        if !all {
            // Its return stack leads into code, behind the gates.
            *ready = Ready::NOT;
            match op {
                Op::All => self.forget(shared, EVERY, ALL),
                Op::Space(asid) => {
                    self.forget(shared, SpaceId::all_of(asid), ALL);
                    self.forget(shared, KERNEL, kernels());
                }
                Op::Range { va, len, .. } => {
                    // Which pages are global there, is not known of so many at once.
                    self.forget(shared, EVERY, va..=va.saturating_add(len - 1));
                }
            }
            return;
        }
        // Of `asid`, or of all.
        let leave = |asid, drop: &dyn Fn() -> Moment| {
            let ticket = shared.spaces.lock().leave(asid);
            let moment = drop();
            shared.spaces.lock().left(asid, ticket);
            moment
        };
        let dropped = match op {
            Op::All => leave(None, &|| cache.forget(None, EVERY, ALL)),
            Op::Space(asid) => leave(Some(asid), &|| {
                let its = cache.forget(None, SpaceId::all_of(asid), ALL);
                its.max(cache.forget(None, KERNEL, kernels()))
            }),
            Op::Range { asid, va, len } => {
                let va = va..=va.saturating_add(len - 1);
                let spaces = asid.map(SpaceId::all_of);
                // A kernel may have other tables in use than those of the program that it runs its marks by.
                let (cpu, is_in) = (self.number, self.is_in(regime));
                let look = &mut |pages: &mut [Asked]| self.look(shared, regime, around, pages);
                let sender = is_in.then_some(Sender { cpu, look });
                cache.unmark_by(sender, spaces.as_ref(), va)
            }
        };
        self.queue(dropped);
    }

    /// EL0's `ic ivau` for the line of a physical address. ARM promises nothing of it before the `dsb`, so it is only noted. A
    /// program names some lines in a row, and they are gone through together.
    pub(crate) fn name(
        &mut self,
        shared: &Shared,
        pa: u64,
        read: impl FnMut(u64, &mut [u32]) -> bool,
    ) {
        let (named, count) = &mut self.named;
        if named[..*count].iter_mut().any(|lines| lines.add(pa)) {
            return;
        }
        if *count == NAMED {
            self.work_off(shared, read);
        }
        let (named, count) = &mut self.named;
        named[*count] = Lines::of(pa);
        *count += 1;
    }

    /// Drops what was made from the lines that were [named](Codes::name), where they say something else now. `read` copies words of memory.
    pub(crate) fn work_off(
        &mut self,
        shared: &Shared,
        mut read: impl FnMut(u64, &mut [u32]) -> bool,
    ) {
        // Nearly always.
        if !self.has_named() {
            return;
        }
        let (named, count) = self.named;
        for lines in &named[..count] {
            self.queue(shared.cache.drop_lines(lines, &mut read));
        }
        self.named.1 = 0;
    }

    pub(crate) const fn has_named(&self) -> bool {
        self.named.1 != 0
    }

    /// The next `dsb` is to wait until nobody runs what was dropped at `moment`.
    pub(crate) fn queue(&mut self, moment: Moment) {
        self.queued = self.queued.max(Some(moment));
    }

    pub(crate) const fn unfinished(&self) -> bool {
        self.queued.is_some() || self.has_named()
    }

    /// [`Codes::finish`] if there is nobody to wait for. Whether it is done.
    pub(crate) fn finish_alone(&mut self, shared: &Shared) -> bool {
        if self.has_named() {
            return false;
        }
        if let Some(moment) = self.queued {
            if !shared.cache.let_go(moment) {
                return false;
            }
            self.queued = None;
        }
        true
    }

    /// The vCPUs, a bit for each, that a `dsb` has to interrupt, as they are in translated code and may run what this one
    /// has dropped. Whoever goes in from now on finds out itself. All that was named is [worked off](Codes::work_off).
    pub(crate) fn behind(&mut self, shared: &Shared) -> u64 {
        assert!(!self.has_named(), "a dsb would return before an ic is done");
        let Some(queued) = &mut self.queued else {
            return 0;
        };
        let (behind, last) = shared.cache.who_is_behind(*queued);
        *queued = last;
        behind
    }

    /// At a `dsb`: waits until every vCPU has let go of what this one has dropped. Those that were [`Codes::behind`] have
    /// been interrupted. This one is out of translated code, so nobody waits for it.
    pub(crate) fn finish(&mut self, shared: &Shared, around: &mut impl Around, mut behind: u64) {
        let Some(moment) = self.queued.take() else {
            return;
        };
        while behind != 0 {
            let cpu = behind.trailing_zeros() as usize;
            let mut turns = 0;
            while shared.cache.is_behind(cpu, moment) && !around.is_held(cpu, turns) {
                turns = turns.wrapping_add(1).max(1);
                around.pause_for(cpu);
            }
            behind &= behind - 1;
        }
    }
}
