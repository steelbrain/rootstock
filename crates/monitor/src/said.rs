//! What `ic`s and `tlbi`s have said, so that the checks know what should be gone by now: for the feature `checks`.
//!
//! Others may run the words that a page had, and go by the entry that a table had, until whoever changed them says so, and nobody sees a
//! store. That may take long: a kernel patches all its code and says it once at the end, and the host takes a vCPU's CPU from it in front
//! of its `tlbi`. So nothing here goes by time.
//!
//! - **A unit** whose page has other words now should be gone if they were its own only in a copy from before an `ic` for one of these
//!   words began, and that `ic` is worked off. Whatever that leaves was compared behind its beginning, so it is as old as that.
//! - **A mark** where the tables lead elsewhere should be gone if the vCPU has looked at the page only before a `tlbi` for it began, and
//!   that is worked off.
//!
//! Neither waits for the `dsb`: what is dropped is found by nobody from then on, and the `dsb` is for who is in it already. All else may
//! be right for now, for a reason that is [counted](Why).
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use cache::{Key, Mapping, Moment, Other};
use mmu::Op;

/// The bytes that an `ic ivau` is for, as the ARM CPU says.
pub(crate) const LINE: u64 = 64;
/// The bytes of all that goes with one of EL1's: the monitor drops what was made from the whole page.
const PAGE: u64 = 1 << 12;
/// Of so many lines or pages it is known when the last `ic` for them was. A program that makes code all the time names 100,000 lines in a few
/// seconds.
const PLACES: usize = 1 << 17;
/// So many `tlbi`s are known, the last ones.
const TLBIS: usize = 1 << 12;
/// The same of the `ic`s for all code.
const FOR_ALL: usize = 1 << 12;

/// What an `ic` is for.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Place {
    /// The line at a physical address: EL0's.
    Line(u64),
    /// The page of 4 KiB: EL1's.
    Page(u64),
    All,
}

impl Place {
    pub(crate) const fn line(pa: u64) -> Place {
        Place::Line(pa & !(LINE - 1))
    }

    pub(crate) const fn page(pa: u64) -> Place {
        Place::Page(pa & !(PAGE - 1))
    }
}

/// When an `ic` was worked off: a moment before that began, and one behind it.
#[derive(Clone, Copy)]
struct Ic {
    began: Moment,
    ended: Moment,
}

struct Tlbi {
    /// The cache's.
    number: u64,
    op: Op,
    /// The only vCPU that it is for.
    cpu: Option<usize>,
}

/// Why a unit with other words than its page, or a mark where the tables lead elsewhere, may be right for now. For a unit that has
/// several, the last one in this order counts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Why {
    /// No `ic` for these words is known, and none is forgotten: it is still to come.
    NoIc,
    /// They were the unit's behind the beginning of the last one. The next is still to come.
    RightSince,
    /// One was not worked off as the look began.
    NotOver,
    /// There may have been one that is forgotten.
    IcForgotten,
    /// No `tlbi` for the page is known since the vCPU looked at it, and none is forgotten: it is still to come.
    NoTlbi,
    /// One named an address of the larger mapping that somebody has found the page by, and not the page's.
    OnlyBlock,
    /// There may have been one that is forgotten.
    TlbiForgotten,
    /// Nobody knows when the vCPU looked at the page.
    LookedWhen,
}

impl Why {
    pub(crate) const ALL: [(Why, &str); 8] = [
        (Why::NoIc, "no ic yet"),
        (Why::RightSince, "right since the last ic"),
        (Why::NotOver, "an ic not over"),
        (Why::IcForgotten, "ic forgotten"),
        (Why::NoTlbi, "no tlbi yet"),
        (Why::OnlyBlock, "a tlbi for its block"),
        (Why::TlbiForgotten, "tlbi forgotten"),
        (Why::LookedWhen, "unknown look"),
    ];
}

/// A page that a vCPU has the mark of.
#[derive(Clone, Copy)]
pub(crate) struct Marked {
    pub(crate) key: Key,
    /// How it was found.
    pub(crate) by: Mapping,
    /// The address space that it is of, if it is one's alone and known.
    pub(crate) asid: Option<u16>,
    /// How many `tlbi`s had begun before the vCPU looked at it last.
    pub(crate) since: Option<u64>,
}

/// What is worked off.
pub(crate) struct Said {
    ics: BTreeMap<Place, Ic>,
    /// Those for all code, the last ones, and which is overwritten next.
    for_all: Vec<Ic>,
    next_for_all: usize,
    /// Behind this moment none is forgotten.
    ics_from: Moment,
    tlbis: Vec<Tlbi>,
    /// The one that is overwritten next.
    next: usize,
    /// From this number on none is forgotten.
    tlbis_from: u64,
    /// How often each [`Why`] was so.
    open: [u64; Why::ALL.len()],
    /// How often all `ic`s were forgotten as there were too many, and how often for want of memory.
    forgot: [u64; 2],
}

/// How many bytes a page has.
pub(crate) const fn bytes(key: &Key) -> u64 {
    if key.frame & 1 == 0 {
        cache::PAGE
    } else {
        PAGE
    }
}

impl Said {
    pub(crate) const fn new() -> Said {
        Said {
            ics: BTreeMap::new(),
            for_all: Vec::new(),
            next_for_all: 0,
            ics_from: Moment(0),
            tlbis: Vec::new(),
            next: 0,
            tlbis_from: 0,
            open: [0; Why::ALL.len()],
            forgot: [0; 2],
        }
    }

    /// An `ic` is worked off. `began`: a moment before that, and `ended`: one behind it. Without `room` it is forgotten at once.
    pub(crate) fn dropped(&mut self, place: Place, began: Moment, ended: Moment, room: bool) {
        if !room || self.ics.len() == PLACES {
            self.ics.clear();
            self.ics_from = ended;
            self.forgot[usize::from(!room)] += 1;
        }
        if !room {
            return;
        }
        let ic = Ic { began, ended };
        if place == Place::All {
            if self.for_all.len() < FOR_ALL {
                self.for_all.push(ic);
            } else {
                let last = core::mem::replace(&mut self.for_all[self.next_for_all], ic);
                self.ics_from = self.ics_from.max(last.ended);
                self.next_for_all = (self.next_for_all + 1) % FOR_ALL;
            }
            return;
        }
        // One that began later says more.
        let known = self.ics.entry(place).or_insert(ic);
        if known.began < began {
            *known = ic;
        }
    }

    /// The marks that a `tlbi` is for are taken. `number`: the cache's, from when it began. Without `room` it is forgotten at once.
    pub(crate) fn unmapped(&mut self, number: u64, op: Op, cpu: Option<usize>, room: bool) {
        let tlbi = Tlbi { number, op, cpu };
        let has_more = room && self.tlbis.len() < TLBIS;
        let forgotten = if has_more && self.tlbis.try_reserve(1).is_ok() {
            return self.tlbis.push(tlbi);
        } else if !room || self.tlbis.is_empty() {
            tlbi
        } else {
            let at = self.next;
            self.next = (self.next + 1) % self.tlbis.len();
            core::mem::replace(&mut self.tlbis[at], tlbi)
        };
        self.tlbis_from = self.tlbis_from.max(forgotten.number + 1);
    }

    /// The `ic` by which a unit of this page should be gone, whose words are others than the page's where `other` says. That was read
    /// behind the moment `before`: a drop that was still to end then may just have come.
    pub(crate) fn has_dropped(
        &mut self,
        key: &Key,
        other: &Other,
        before: Moment,
    ) -> Result<Place, Why> {
        let of = |(&place, &ic): (&Place, &Ic)| (place, ic);
        let start = key.at(0);
        let end = start + bytes(key);
        let pages = self.ics.range(Place::Page(start)..Place::Page(end)).map(of);
        let lines = self.ics.range(Place::Line(start)..Place::Line(end));
        let is_other = |line: u64| {
            let n = ((line - start) / LINE) as usize;
            other.lines[n / 64] >> (n % 64) & 1 != 0
        };
        let lines = lines.map(of).filter(|(place, _)| match place {
            Place::Line(at) => is_other(*at),
            Place::Page(_) | Place::All => false,
        });
        let for_all = self.for_all.iter().map(|&ic| (Place::All, ic));
        let mut why = if other.since < self.ics_from {
            Why::IcForgotten
        } else {
            Why::NoIc
        };
        for (place, ic) in pages.chain(lines).chain(for_all) {
            why = why.max(if ic.began < other.since {
                Why::RightSince
            } else if ic.ended > before {
                Why::NotOver
            } else {
                return Ok(place);
            });
        }
        self.open[why as usize] += 1;
        Err(why)
    }

    /// The `tlbi` by which vCPU `cpu` should have lost the mark of a page, where its tables don't lead any more.
    pub(crate) fn has_unmapped(&mut self, cpu: usize, page: &Marked) -> Result<Op, Why> {
        let mut why = Why::LookedWhen;
        if let Some(since) = page.since {
            let whose = |tlbi: &&Tlbi| tlbi.cpu.is_none_or(|its| its == cpu);
            let since_then = self.tlbis.iter().filter(|tlbi| tlbi.number >= since);
            let its = since_then.filter(whose);
            let its = its.max_by_key(|tlbi| is_for(tlbi.op, page));
            let hits = its.map(|tlbi| (is_for(tlbi.op, page), tlbi.op));
            why = match hits {
                Some((Hits::Page, op)) => return Ok(op),
                _ if since < self.tlbis_from => Why::TlbiForgotten,
                Some((Hits::Block, _)) => Why::OnlyBlock,
                Some((Hits::Nothing, _)) | None => Why::NoTlbi,
            };
        }
        self.open[why as usize] += 1;
        Err(why)
    }

    /// How often all `ic`s were forgotten as there were too many, and how often for want of memory. A unit that stays wrongly behind one of
    /// these is not found.
    pub(crate) fn forgot(&self) -> [u64; 2] {
        self.forgot
    }

    /// How often what was so.
    #[cfg_attr(test, expect(dead_code, reason = "its user is not in the tests"))]
    pub(crate) fn open(&self) -> impl Iterator<Item = (&'static str, u64)> {
        Why::ALL
            .iter()
            .map(|&(why, name)| (name, self.open[why as usize]))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Hits {
    Nothing,
    /// The mapping that somebody has found the page by, elsewhere.
    Block,
    Page,
}

fn is_for(op: Op, page: &Marked) -> Hits {
    let its_own = |asid| !page.by.global && page.asid == Some(asid);
    match op {
        Op::All => Hits::Page,
        Op::Space(asid) if its_own(asid) => Hits::Page,
        // What is global goes with any address space's.
        Op::Range { asid, va, len } if asid.is_none_or(|asid| page.by.global || its_own(asid)) => {
            let first = page.key.va_page;
            let meets = |first: u64, last: u64| va <= last && first <= va.saturating_add(len - 1);
            let around = (1u64 << page.by.bits.min(63)) - 1;
            if meets(first, first + (bytes(&page.key) - 1)) {
                Hits::Page
            } else if meets(first & !around, first | around) {
                Hits::Block
            } else {
                Hits::Nothing
            }
        }
        Op::Space(_) | Op::Range { .. } => Hits::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use cache::{Key, Mapping, Moment, Other};
    use mmu::Op;
    use unit::Ctx;

    use super::{LINE, Marked, PLACES, Place, Said, TLBIS, Why};

    /// A page of 16 KiB.
    const PAGE: Key = Key {
        frame: 0x8000,
        va_page: 0x1_0000,
        ctx: Ctx(0),
    };

    fn after(place: Place) -> Said {
        let mut said = Said::new();
        said.dropped(place, Moment(10), Moment(20), true);
        said
    }

    /// A unit that was right at this moment, with another word in this line.
    fn unit(since: u64, line: usize) -> Other {
        let mut lines = [0; 4];
        lines[line / 64] = 1 << (line % 64);
        Other {
            since: Moment(since),
            lines,
        }
    }

    #[test]
    fn a_unit_from_before_an_ic_for_its_page_should_be_gone_by_then() {
        for place in [Place::page(0x9004), Place::line(0x8044), Place::All] {
            let mut said = after(place);
            let mut looks =
                |since, before| said.has_dropped(&PAGE, &unit(since, 1), Moment(before));
            assert_eq!(looks(9, 30), Ok(place));
            assert_eq!(looks(10, 20), Ok(place), "it began behind that moment");
            assert_eq!(looks(11, 30), Err(Why::RightSince), "{place:x?}");
            assert_eq!(looks(9, 19), Err(Why::NotOver), "{place:x?}");
        }
    }

    #[test]
    fn an_ic_for_other_words_says_nothing_of_a_unit() {
        // EL0's is for its line alone, and the others of a page may have theirs still to come.
        for place in [
            Place::line(0x8080),
            Place::page(0xc000),
            Place::line(0x7fc0),
        ] {
            let gone = after(place).has_dropped(&PAGE, &unit(0, 1), Moment(30));
            assert_eq!(gone, Err(Why::NoIc), "{place:x?}");
        }
    }

    #[test]
    fn an_ic_that_ends_behind_a_later_one_changes_nothing() {
        let mut said = after(Place::page(0x8000));
        said.dropped(Place::page(0x8000), Moment(5), Moment(25), true);
        let gone = said.has_dropped(&PAGE, &unit(7, 0), Moment(21));
        assert_eq!(gone, Ok(Place::page(0x8000)));
    }

    #[test]
    fn a_page_looked_at_before_a_tlbi_for_it_should_be_lost() {
        let range = |asid, va, len| Op::Range { asid, va, len };
        let va = PAGE.va_page;
        let of = |global, bits| Marked {
            key: PAGE,
            by: Mapping { global, bits },
            asid: (!global).then_some(3),
            since: Some(5),
        };
        let (own, global, wide) = (of(false, 14), of(true, 14), of(false, 21));
        for (op, page, is) in [
            (Op::All, own, Ok(())),
            (Op::Space(3), own, Ok(())),
            (Op::Space(4), own, Err(Why::NoTlbi)),
            (Op::Space(3), global, Err(Why::NoTlbi)),
            (range(None, va, 0x4000), own, Ok(())),
            (range(Some(3), va, 0x4000), own, Ok(())),
            (range(Some(4), va, 0x4000), own, Err(Why::NoTlbi)),
            (range(Some(4), va, 0x4000), global, Ok(())),
            // A part of the page, and the pages beside it.
            (range(None, va + 0x1000, 0x1000), own, Ok(())),
            (range(None, va - 0x4000, 0x4000), own, Err(Why::NoTlbi)),
            (range(None, va + 0x4000, 0x4000), own, Err(Why::NoTlbi)),
            (range(None, va + 0x4000, 0x4000), wide, Err(Why::OnlyBlock)),
        ] {
            let mut said = Said::new();
            said.unmapped(5, op, None, true);
            assert_eq!(said.has_unmapped(1, &page).map(|_| ()), is, "{op:x?}");
            let later = Marked {
                since: Some(6),
                ..page
            };
            assert_eq!(said.has_unmapped(1, &later), Err(Why::NoTlbi), "{op:x?}");
        }
        for (cpu, is_its) in [(1, true), (2, false)] {
            let mut said = Said::new();
            said.unmapped(5, Op::All, Some(cpu), true);
            assert_eq!(said.has_unmapped(1, &own).is_ok(), is_its);
        }
    }

    /// As many as a program names that makes code for some seconds.
    #[test]
    fn a_unit_from_before_an_ic_is_found_behind_a_hundred_thousand_others() {
        let mut said = after(Place::page(0x8000));
        for n in 0..100_000 {
            let line = Place::line(0x10_0000 + n * LINE);
            said.dropped(line, Moment(30), Moment(40), true);
        }
        let ic = said.has_dropped(&PAGE, &unit(5, 0), Moment(50));
        assert_eq!(ic, Ok(Place::page(0x8000)));
        assert_eq!(said.forgot(), [0, 0]);
    }

    #[test]
    fn what_there_is_no_room_for_may_have_been() {
        let mut said = after(Place::page(0x8000));
        for n in 0..PLACES as u64 {
            said.dropped(
                Place::page(0x10_0000 + n * 4096),
                Moment(30),
                Moment(40),
                true,
            );
        }
        assert!(said.ics.len() <= PLACES);
        assert_eq!(said.forgot(), [1, 0]);
        let mut looks = |since| said.has_dropped(&PAGE, &unit(since, 0), Moment(50));
        assert_eq!(looks(5), Err(Why::IcForgotten));
        assert_eq!(looks(40), Err(Why::NoIc));

        let page = |since| Marked {
            key: PAGE,
            by: Mapping::PAGE,
            asid: Some(3),
            since: Some(since),
        };
        let mut said = Said::new();
        said.unmapped(0, Op::All, None, true);
        for number in 1..=TLBIS as u64 {
            said.unmapped(number, Op::Space(4), None, true);
        }
        assert_eq!(said.has_unmapped(0, &page(0)), Err(Why::TlbiForgotten));
        assert_eq!(said.has_unmapped(0, &page(1)), Err(Why::NoTlbi));
        said.unmapped(TLBIS as u64 + 1, Op::All, None, false);
        assert_eq!(said.has_unmapped(0, &page(1)), Err(Why::TlbiForgotten));
    }
}
