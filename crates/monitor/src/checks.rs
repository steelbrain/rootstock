//! Whether what a vCPU may enter is what ARM's tables lead to: the feature `checks`, for whoever changes how marks, spaces
//! or return stacks come and go. A vCPU that enters the wrong page is seen here at once, and not when a program goes astray
//! some time later.
//!
//! Before some of the entries into translated code, this looks at these things, and says in the log what is wrong and how
//! much it has compared:
//!
//! - **The space.** EL0 runs by the marks of the program whose tables are in use.
//! - **The marks**, as gates read them, of some pages at each look, and all of them in turn. ARM's tables lead to the same
//!   frame. An entry that is gone or another may have its `TLBI` still to come, and only one that has been says that the mark
//!   should be gone: [`said`](crate::said). One exception: what EL0 has found by a global mapping counts for all programs, as in a
//!   TLB, also for one whose own tables don't have that part yet.
//! - **The return stack**, which leads behind the gates. It has whole pairs where an instruction begins. Each pair's unit is of
//!   a page that the vCPU has the mark of, or is about to let go of, and ARM's tables lead to its frame. The code there goes on at
//!   the pair's ARM address.
//! - **Units**: the one to be entered, those of the return stack, and some of the pages with marks. Their code is what was
//!   placed, each way out leads to the unit of its ARM address and past no gate that it has to ask, each gate asks for its
//!   own page's mark, and the page still has the words that the unit was made from. If it hasn't, the `IC IVAU` may be still to
//!   come, and only one that has been says that the unit should be gone: [`said`](crate::said).
//! - **An interrupt between the call and the jump** with which a unit goes to a stub, once in each unit that is looked at, as if one
//!   had come there: the only place where a word on the return stack is no half of a pair.
//! - **The lookup table** of the context, some entries at each look.
//! - **Each translation**, which is made a second time by a translator that has made nothing before, from the same words and
//!   with the same answers from memory. And units that are there, of the file of an earlier start too: see [`again`].
//!
//! What it does not see: registers and flags on the way in, and a translation that is wrong each time. The tests of `xlate` and
//! the program `endings` of `bare` are for those. Nor a `dsb` that ends too early: a vCPU that goes on in old code meanwhile
//! enters nothing, so nobody looks. So a run without a line here says nothing of that. The programs `recode`, `straddle` and
//! `allocator` of `bare` do, whose own answers would be others. For them some requests are [late](held_back) here.
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
#[cfg(feature = "selftest")]
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use cache::{Flaw, Key, Moment, UnitId};
use mmu::{Access, Op, Regime, Tables, Walker};
use unit::Ctx;

use crate::codes::{Around, Codes, Shared, words};
use crate::host::cache;
use crate::lock::Lock;
use crate::log::log;
use crate::said::{self, Place, Said};
use crate::start::boot;
use crate::vcpus::{self, El};
use crate::x86::rdtsc;
use crate::{code, guest, heap, layout, store};
use again::Came;

pub(crate) mod again;
pub(crate) mod held_back;

/// Every so many entries to EL0, and to EL1.
const EVERY: [u64; 2] = [4, 16];
/// Pairs of the return stack at each look.
const PAIRS: u64 = 6;
/// Units of the pages with marks at each look.
const UNITS: usize = 4;
/// So many units aren't made again soon.
const LAST: usize = 1 << 14;
/// In a machine with more vCPUs than [`FEW`], one whose check took longer than a second divided by this goes without checks for as long as that took.
const LONG: u64 = 1000;
/// With no more than so many each entry has its check, whatever it takes. On a host with 4 CPUs a third of all entries would go without otherwise.
const FEW: u32 = 16;
/// Lines about what is wrong, of each vCPU.
const LINES: u64 = 24;

static SAID: Lock<Said> = Lock::new(Said::new());
/// The entries that were looked at, of all vCPUs.
#[cfg(feature = "selftest")]
pub(crate) static LOOKS: AtomicU64 = AtomicU64::new(0);
/// What they found wrong.
#[cfg(feature = "selftest")]
pub(crate) static ALARMS: AtomicU64 = AtomicU64::new(0);

/// What ARM's tables say of a page of code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Found {
    Same,
    /// No mapping, or one that may not be run.
    Nothing,
    /// The frame.
    Another(u64),
}

impl Found {
    /// Another program has found the page by a global mapping, and this one has nothing there.
    fn is_borrowed(self, is_common: bool) -> bool {
        self == Found::Nothing && is_common
    }
}

fn found(tables: &impl Tables, regime: &Regime, key: &Key, el0: bool) -> Found {
    let leaf = Walker::new(tables, regime).walk(key.va_page, el0).ok();
    let leaf = leaf.filter(|leaf| leaf.check(Access::Fetch, el0, false).is_ok());
    let frame = leaf.map(|leaf| cache::frame(leaf.at(key.va_page), words(regime, &leaf)));
    match frame {
        None => Found::Nothing,
        Some(frame) if frame == key.frame => Found::Same,
        Some(frame) => Found::Another(frame),
    }
}

pub(crate) struct Checks {
    entries: [u64; 2],
    places: [cache::Place; 2],
    /// EL0's `ic`s since the last `dsb`.
    named: Vec<(Place, Moment)>,
    /// A page's words.
    words: Vec<u32>,
    turn: usize,
    /// The page that a unit is made again of next, and the last ones that were.
    next: Option<Key>,
    done: BTreeSet<UnitId>,
    /// Parts of units that were made again, those of them whose instructions came elsewhere, and those that came otherwise and can't be
    /// compared: as memory may say something else now, as nobody knows what an earlier start made them by, or as this one has forgotten it.
    again: [u32; 5],
    /// Pages, pairs, spaces and units that were compared.
    compared: [u64; 4],
    /// Pages that EL0 may enter by another program's global mapping, while its own tables don't lead there.
    borrowed: u64,
    wrong: u64,
    /// As many had been compared at the last line about that.
    told: u64,
    /// The vCPU goes on without checks until then, by the host's clock.
    from: u64,
    /// Entries that nobody looked at, as the check before had taken too long.
    left_out: u64,
}

fn is_one_late() -> bool {
    #[cfg(feature = "selftest")]
    return crate::plant::is_any();
    #[cfg(not(feature = "selftest"))]
    false
}

impl Checks {
    pub(crate) const fn new() -> Checks {
        Checks {
            entries: [0; 2],
            places: [cache::Place::FIRST; 2],
            named: Vec::new(),
            words: Vec::new(),
            turn: 0,
            next: None,
            done: BTreeSet::new(),
            again: [0; 5],
            compared: [0; 4],
            borrowed: 0,
            wrong: 0,
            told: 0,
            from: 0,
            left_out: 0,
        }
    }

    /// When a check of this entry begins, or `None` if the vCPU is to go on without one.
    ///
    /// All vCPUs' checks take turns at the cache. 63 vCPUs on a host's 4 CPUs had more to compare at each tick of their timers than was done by the next one,
    /// so they stood in line there, and the guest got nowhere: Linux came up in 3 s, or in 187, or not in 300.
    pub(crate) fn begin(&mut self) -> Option<u64> {
        let now = rdtsc();
        let is_in = now >= self.from || is_one_late();
        self.left_out += u64::from(!is_in);
        is_in.then_some(now)
    }

    /// The check that [began](Self::begin) then is done.
    pub(crate) fn end(&mut self, began: u64) {
        let now = rdtsc();
        let took = now.saturating_sub(began);
        if boot().cpus > FEW && took > boot().tsc_hz / LONG {
            self.from = now + took;
        }
    }

    fn say(&mut self, cpu: usize, what: core::fmt::Arguments) {
        self.wrong += 1;
        #[cfg(feature = "selftest")]
        ALARMS.fetch_add(1, Relaxed);
        if self.wrong <= LINES {
            log!("checks: WRONG on cpu {cpu}: {what}");
        }
    }

    /// Before vCPU `cpu` enters translated code of a level, at `rip` and with `rsp`.
    pub(crate) fn look(
        &mut self,
        (cpu, codes, shared): (usize, &Codes, &Shared),
        regime: &Regime,
        around: &mut impl Around,
        (ctx, rip, rsp): (Ctx, u64, u64),
    ) {
        let el = El::of(ctx);
        let el0 = el == El::El0;
        let level = usize::from(!el0);
        self.entries[level] += 1;
        let is_due = is_one_late() || self.entries[level].is_multiple_of(EVERY[level]);
        if !is_due || !regime.on {
            return;
        }
        if el0 {
            self.compared[2] += 1;
            if !codes.is_in(regime) {
                self.say(
                    cpu,
                    format_args!("EL0 goes by the marks of another program"),
                );
                return;
            }
        }
        #[cfg(feature = "selftest")]
        LOOKS.fetch_add(1, Relaxed);
        self.look_at_marks((cpu, codes, shared), regime, around, el0);
        self.look_at_returns((cpu, shared), regime, around, (el, rip, rsp));
        self.look_at_unit((cpu, shared), rip);
        self.turn = self.turn.wrapping_add(1);
        if let Some(flaw) = shared.cache.look_over_table(ctx, self.turn) {
            self.say(cpu, format_args!("the lookup table has {flaw:x?}"));
        }
        let all = self.compared.iter().sum::<u64>();
        if all >= self.told + self.told.clamp(1 << 12, 1 << 21) {
            self.told = all;
            let [pages, pairs, spaces, units] = self.compared;
            let (borrowed, wrong) = (self.borrowed, self.wrong);
            let left_out = self.left_out;
            let entries = left_out + self.entries.iter().sum::<u64>();
            let ([again, elsewhere, said, unknown, forgotten], without) =
                (self.again, again::without());
            log!(
                "checks: cpu {cpu} compared {pages} pages, {borrowed} of them of a region that only others have mapped, {pairs} returns, {spaces} spaces and {units} units, and made {again} parts of units again, {elsewhere} lay elsewhere; {said} may differ by what memory says now, {unknown} might by what an earlier start knew and {forgotten} could by what this one has forgotten: {wrong} wrong; {without} times a vCPU had no memory to make a unit again; of {entries} entries {left_out} unchecked, as the check before had taken long"
            );
            let forgot = SAID.lock().forgot();
            tell_of_forgotten(forgot);
            for (why, times) in SAID.lock().open().filter(|&(_, times)| times != 0) {
                log!(
                    "checks: all vCPUs: {times} times other words or an entry elsewhere, but {why}"
                );
            }
        }
    }

    fn look_at_marks(
        &mut self,
        (cpu, codes, shared): (usize, &Codes, &Shared),
        regime: &Regime,
        around: &mut impl Around,
        el0: bool,
    ) {
        let (cache, before) = (&shared.cache, shared.cache.now());
        let asid = crate::codes::program(regime).0;
        let place = &mut self.places[usize::from(!el0)];
        let marked = cache.marked(cpu, !el0, place);
        let pages = marked.iter().flat_map(|its| &its.pages);
        let from = self.turn % 32 / UNITS * UNITS;
        self.next = pages.clone().nth(from).copied();
        for key in pages.skip(from).take(UNITS) {
            self.compared[3] += 1;
            let words = &mut self.words;
            let flaw =
                cache.look_over_one_of(key, self.turn, code::get(), |key| guest::words(key, words));
            if let Some(flaw) = flaw {
                self.has(cpu, format_args!("a unit of {key:x?}"), key, flaw, before);
            }
        }
        for (number, is_common, key) in marked.iter().flat_map(|its| {
            its.pages
                .iter()
                .map(|&key| (its.number, its.is_common, key))
        }) {
            // Where EL1 has run nothing in the low half, its marks there may be of the tables before: nobody took them.
            if !el0 && !codes.has_run_low() && crate::codes::is_low(key.va_page) {
                continue;
            }
            self.compared[0] += 1;
            let is = around.look(|tables| found(tables, regime, &key, el0));
            self.borrowed += u64::from(is.is_borrowed(is_common));
            if is == Found::Same || is.is_borrowed(is_common) {
                continue;
            }
            // An entry may change at any time, and the `tlbi` come much later. Only what the vCPU has walked to counts.
            let Some((by, since)) = cache.walked(cpu, number, &key) else {
                continue;
            };
            let page = said::Marked {
                key,
                by,
                asid: (!is_common).then_some(asid),
                since,
            };
            let tlbi = SAID.lock().has_unmapped(cpu, &page);
            // Neither lost nor given again meanwhile.
            let is_still = || {
                cache.lets_in(cpu, number, &key)
                    && cache.walked(cpu, number, &key) == Some((by, since))
            };
            if let Ok(op) = tlbi
                && is_still()
            {
                self.say(
                    cpu,
                    format_args!(
                        "the mark of {key:x?} stays, where the tables have {is:x?}, behind {op:x?}"
                    ),
                );
            }
        }
    }

    fn look_at_returns(
        &mut self,
        (cpu, shared): (usize, &Shared),
        regime: &Regime,
        around: &mut impl Around,
        (el, rip, rsp): (El, u64, u64),
    ) {
        let cache = &shared.cache;
        // Within an instruction there may be half a pair, or what a stub is about to take off. The way back from a call begins with
        // half of one, in a row that is never started again.
        // SAFETY: the vCPU is about to go there.
        let here = unsafe { cache.origin(rip) };
        let begins = |here: &cache::Origin| here.start == rip && here.row.commit != 0;
        if let Some(here) = here.filter(begins)
            && !rsp.is_multiple_of(16)
        {
            let pc = here.pc;
            self.say(
                cpu,
                format_args!(
                    "{el:?} begins {pc:#x} with half a pair on its return stack, at {rsp:#x}"
                ),
            );
        }
        for above in 0..PAIRS {
            let Some([host, pc]) = vcpus::pair(cpu as u32, el, rsp, above) else {
                return;
            };
            // SAFETY: the vCPU may return there now, so the unit's memory is still its own.
            let Some(origin) = (unsafe { cache.origin(host) }) else {
                // The end of the stack.
                return;
            };
            let key = origin.key;
            self.compared[1] += 1;
            let is = around.look(|tables| found(tables, regime, &key, el == El::El0));
            // A call may be the last word of its page. Its unit goes on from there to the next page as any other does.
            let is_there = pc.wrapping_sub(key.va_page) <= cache::PAGE;
            let goes_on = [0, 4].map(|before| origin.pc.wrapping_add(before));
            let is_there = is_there && goes_on.contains(&pc);
            self.look_at_unit((cpu, shared), host);
            let has_lost = cache.has_lost(cpu, &key);
            // With another frame there the `dsb` of the change is done, unless the vCPU is to look before it goes in.
            let is_another = matches!(is, Found::Another(_)) && cache.is_quiet_since_all(cpu);
            if !is_there || is_another || has_lost {
                self.say(
                    cpu,
                    format_args!(
                        "{el:?} may return to {pc:#x} by {key:x?}, its mark is lost: {has_lost}, and the tables have {is:x?}"
                    ),
                );
            }
        }
    }

    /// A unit that is to be made again, and its page: the one to be entered, or another one of now and then. Each of them once.
    pub(crate) fn next(&mut self, shared: &Shared, rip: u64) -> Option<(Key, cache::Image)> {
        let cache = &shared.cache;
        let is_new = |unit: &UnitId| !self.done.contains(unit);
        let here = cache.unit_at(rip).filter(is_new);
        let other = || cache.unit_of(&self.next?, self.turn).filter(is_new);
        let unit = here.or_else(other)?;
        self.next = None;
        if self.done.len() == LAST {
            self.done.clear();
        }
        self.done.insert(unit);
        cache.stop_at_jumps(unit);
        cache.image(unit)
    }

    /// What has come of its parts.
    pub(crate) fn came(&mut self, cpu: usize, key: &Key, parts: &[Came]) {
        let unit = format_args!("a unit of {key:x?}");
        for part in parts {
            self.again[0] += 1;
            match *part {
                Came::Same => {}
                Came::Elsewhere => self.again[1] += 1,
                Came::Forgotten => self.again[4] += 1,
                Came::Unknown(at, has_read) => {
                    let times = &mut self.again[if has_read { 2 } else { 3 }];
                    *times += 1;
                    if u64::from(*times) <= LINES {
                        let why = if has_read {
                            "memory may say something else now"
                        } else {
                            "an earlier start made it"
                        };
                        log!("checks: {unit} is not compared from byte {at:#x} on: {why}");
                    }
                }
                Came::Word(word) => self.say(
                    cpu,
                    format_args!(
                        "{unit} has a part that is made from word {word:#x}, and doesn't say so"
                    ),
                ),
                Came::Entry(word) => self.say(
                    cpu,
                    format_args!("{unit} is not entered at {word:#x} as its parts are"),
                ),
                Came::Other(at) => self.say(
                    cpu,
                    format_args!(
                        "a unit of {key:x?} is another when it is made again, from byte {at:#x} on"
                    ),
                ),
            }
        }
    }

    /// The unit that has a host address, where the vCPU is about to be.
    fn look_at_unit(&mut self, (cpu, shared): (usize, &Shared), at: u64) {
        let (words, before) = (&mut self.words, shared.cache.now());
        let looked = (shared.cache).look_over(at, code::get(), |key| guest::words(key, words));
        let Some((_, key, flaw)) = looked else {
            return;
        };
        self.compared[3] += 1;
        if let Some(flaw) = flaw {
            let unit = format_args!("the unit of {key:x?} at {at:#x}");
            self.has(cpu, unit, &key, flaw, before);
        }
    }

    /// A unit has a flaw, whose page's words are at hand. `before`: a moment before the look.
    fn has(
        &mut self,
        cpu: usize,
        unit: core::fmt::Arguments,
        key: &Key,
        flaw: Flaw,
        before: Moment,
    ) {
        let Flaw::Words(other) = flaw else {
            return self.say(cpu, format_args!("{unit} has {flaw:x?}"));
        };
        let ic = SAID.lock().has_dropped(key, &other, before);
        if let Ok(ic) = ic {
            self.say(
                cpu,
                format_args!("{unit} stays, whose words were others before the ic for {ic:x?}"),
            );
        }
    }

    /// EL0's `ic ivau` for the line of a physical address, which is worked off by the time that its `dsb` ends.
    pub(crate) fn names(&mut self, pa: u64) {
        /// More than any program names between two `dsb`s, but for one that tries.
        const MOST: usize = 1 << 14;
        let began = cache().now();
        if self.named.len() < MOST && self.named.try_reserve(1).is_ok() {
            self.named.push((Place::line(pa), began));
        } else {
            remember(Place::All, began, began, false);
        }
    }

    /// All that this vCPU has named is worked off.
    pub(crate) fn has_worked_off(&mut self) {
        for (line, began) in self.named.drain(..) {
            dropped(line, began);
        }
    }
}

/// Whether units may be made a second time, and what was said and made be remembered. Not [`store::has_room_to_spare`]: a busy guest leaves less than
/// that for minutes, in which three of four units were made once alone and hardly any was compared. What is remembered takes some 10 MiB at most, and
/// half of what units are made in stays free.
pub(crate) fn has_room() -> bool {
    const LEFT: u64 = 3 << 20;
    heap::left() * layout::PAGE > LEFT.max(store::work() / 2)
}

/// An `ic` is worked off that began behind the moment `began`.
pub(crate) fn dropped(place: Place, began: Moment) {
    let (ended, room) = (cache().now(), has_room());
    remember(place, began, ended, room);
}

/// Says it at the first one forgotten too, as a machine may end before a vCPU says how much it has compared.
fn remember(place: Place, began: Moment, ended: Moment, room: bool) {
    let (before, forgot) = {
        let mut said = SAID.lock();
        let before = said.forgot();
        said.dropped(place, began, ended, room);
        (before, said.forgot())
    };
    if before == [0; 2] {
        tell_of_forgotten(forgot);
    }
}

/// `cargo xtask vm --checks` looks for this line.
fn tell_of_forgotten([full, without]: [u64; 2]) {
    if full + without != 0 {
        log!(
            "checks: BLIND: all ics forgotten {full} times as there were too many and {without} times for want of memory: a unit that should have gone by one of them is not found"
        );
    }
}

/// The marks that a `tlbi` is for are taken: `number` is the [cache's](cache::Cache::tlbi), and `cpu` the only vCPU that it is for.
pub(crate) fn unmapped(number: u64, op: Op, cpu: Option<usize>) {
    SAID.lock().unmapped(number, op, cpu, has_room());
}
