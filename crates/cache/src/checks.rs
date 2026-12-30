//! What a vCPU may enter, for a monitor that compares it with ARM's tables: the feature `checks`.

use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use unit::{CALL_NEXT, Ctx, JMP, Reloc};

use crate::links::{displacement_of, word_of};
use crate::pages::{Gate, Start};
use crate::runs::{Mapping, Runs};
use crate::x86::{
    EXIT_CALL, FRONT, FRONT_GATE_LEN, INT3, SHUT_LEN, displacement, front_gate, gate_to,
};
use crate::{Addresses, Cache, Image, Inner, Key, MARKS, Moment, UnitId, level};

/// Some pages of a run whose mark a vCPU has, as the gates read it.
#[derive(Debug)]
pub struct Marked {
    pub number: u32,
    /// EL0 has found them by global mappings, for all programs.
    pub is_common: bool,
    pub pages: Vec<Key>,
}

/// Where the last look has ended: a run's number, and how many of its pages have been seen.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    number: u32,
    seen: usize,
}

impl Place {
    pub const FIRST: Place = Place { number: 0, seen: 0 };
}

/// What is wrong with a unit as it lies in memory, or with a way into it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flaw {
    /// A byte of its code, so far from its start, is not what was placed.
    Code { at: u32, is: u8, was: u8 },
    /// Its exit to an ARM address leads to a host address that is not the way there.
    Exit { pc: u64, host: u64 },
    /// A branch to an address in a register, or one of its guesses, leads to neither its next guess nor its end.
    Branch { host: u64 },
    /// A gate has another mark or another entry than its own.
    Gate { pc: u64, host: u64 },
    /// The lookup table leads to something else than the way to the ARM address.
    Entry { pc: u64, host: u64 },
    /// The page has other words now than it was made from. Nobody has said so yet, which may be still to come.
    Words(Other),
}

/// Where a page has other words than one of its units.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Other {
    /// They were the unit's in a copy that was begun behind this moment. Whatever was [dropped](Cache::drop_frame) since is
    /// no word for the unit, so if this page was, the unit should have gone.
    pub since: Moment,
    /// A bit for each line of 64 bytes, from the page's first on, that has another word than the unit was made from.
    pub lines: [u64; 4],
}

/// The words of a line that an `ic ivau` is for.
const LINE: usize = 16;

/// Where the jumps to stubs are that stand behind a call of themselves.
fn jumps_of(code: &[u8], relocs: impl Iterator<Item = Reloc>) -> impl Iterator<Item = u32> {
    relocs.filter_map(|reloc| {
        let Reloc::Stub { at, .. } = reloc else {
            return None;
        };
        code[..at as usize].ends_with(&CALL_NEXT).then(|| at - 1)
    })
}

/// How many entries of a lookup table one look goes through.
const ENTRIES: u32 = 32;

/// How many pages one look gives, and how many numbers it goes through for them.
const PAGES: usize = 32;
pub(crate) const NUMBERS: usize = 2048;

impl Cache {
    /// The next pages, in the order of the runs' numbers and round again, that gates let vCPU `cpu` into at a level.
    pub fn marked(&self, cpu: usize, el1: bool, place: &mut Place) -> Option<Marked> {
        let runs = self.runs.as_ref()?;
        for _ in 0..NUMBERS {
            let Place { number, seen } = *place;
            let marked = Some(()).filter(|()| runs.marks.has(cpu, number));
            let marked = marked.and_then(|()| runs.pages_of(number, el1, seen, PAGES));
            if let Some((is_common, pages)) = marked
                && !pages.is_empty()
            {
                place.seen += pages.len();
                return Some(Marked {
                    number,
                    is_common,
                    pages,
                });
            }
            *place = Place {
                number: (number + 1) % MARKS as u32,
                seen: 0,
            };
        }
        None
    }

    /// Whether gates let vCPU `cpu` into the page now, as one of the run with that number.
    #[must_use]
    pub fn lets_in(&self, cpu: usize, number: u32, key: &Key) -> bool {
        (self.runs.as_ref()).is_some_and(|runs| runs.has_page(number, key) && runs.has(cpu, number))
    }

    /// A `TLBI` begins, of any vCPU. Its number, one more each time.
    #[must_use]
    pub fn tlbi(&self) -> u64 {
        self.runs.as_ref().map_or(0, |runs| runs.tlbi())
    }

    /// By which mapping a page of the run with that number was found, and how many `TLBI`s had begun before vCPU `cpu` looked last whether
    /// its tables lead there. One with that number or a later one is none that the look has seen all of. `None`: that is not known, or the
    /// page is not of the run.
    #[must_use]
    pub fn walked(&self, cpu: usize, number: u32, key: &Key) -> Option<(Mapping, Option<u64>)> {
        self.runs.as_ref()?.walked(cpu, number, key)
    }

    /// Whether vCPU `cpu`, which is in no translated code, has lost the mark of a page without a moment for it: it would go on there
    /// by its return stack, and nobody would wait for it.
    ///
    /// Whoever takes a mark counts the moment only behind that, but with one of these three locks held all the time. So with
    /// all of them here, either both have been done or none.
    #[must_use]
    pub fn has_lost(&self, cpu: usize, key: &Key) -> bool {
        let Some(runs) = &self.runs else {
            return false;
        };
        let inner = self.inner.lock();
        let number = inner.number(key);
        let has = |runs: &Runs, number| runs.holding(cpu, number, || runs.has(cpu, number));
        let has = number.is_some_and(|number| has(runs, number));
        !has && self.is_quiet_since_all(cpu)
    }

    /// Whether vCPU `cpu` has been quiet since every drop that there was.
    #[must_use]
    pub fn is_quiet_since_all(&self, cpu: usize) -> bool {
        self.moments.is_quiet_since_all(cpu)
    }

    /// Compares the unit that has this host address, in its code, its stubs or its gates, with what was placed, and each way out
    /// of it and into it with where that is to lead. `words` gives those that its page has now. `None`: no unit has the address.
    pub fn look_over<'a>(
        &self,
        host: u64,
        addresses: &dyn Addresses,
        words: impl FnOnce(&Key) -> &'a [u32],
    ) -> Option<(UnitId, Key, Option<Flaw>)> {
        let inner = self.inner.lock();
        let (_, slot) = inner.placed.whose(host)?;
        let key = inner.placed.of(slot).key();
        Some((inner.id(slot), key, inner.flaw(slot, addresses, words)))
    }

    /// The same for one unit of a page, another one with each `turn`.
    pub fn look_over_one_of<'a>(
        &self,
        key: &Key,
        turn: usize,
        addresses: &dyn Addresses,
        words: impl FnOnce(&Key) -> &'a [u32],
    ) -> Option<Flaw> {
        let inner = self.inner.lock();
        inner.flaw(inner.one_of(key, turn)?, addresses, words)
    }

    /// A unit's name, by any host address of its code, its stubs or its gates. For a vCPU that is about to go there: otherwise it may be another one's by now.
    /// Without the lock, as each vCPU asks at each entry. Sixty that took it for that on four CPUs all stood in line at each tick of their timers.
    #[must_use]
    pub fn unit_at(&self, host: u64) -> Option<UnitId> {
        self.left.named(host)
    }

    /// One unit of a page, another one with each `turn`.
    #[must_use]
    pub fn unit_of(&self, key: &Key, turn: usize) -> Option<UnitId> {
        let inner = self.inner.lock();
        Some(inner.id(inner.one_of(key, turn)?))
    }

    /// The page of a unit, and what it was placed from.
    #[must_use]
    pub fn image(&self, unit: UnitId) -> Option<(Key, Image)> {
        let inner = self.inner.lock();
        let placed = inner.placed(unit)?;
        Some((placed.key(), placed.image.clone()))
    }

    /// Has the next vCPU that comes to a stub's jump in this unit stop there: at an `int3`, for which it calls [`Cache::pass_jump`].
    /// The call in front of the jump has left a word on the return stack, so this is where an interrupt does the most harm, and it
    /// seldom comes there by itself.
    pub fn stop_at_jumps(&self, unit: UnitId) {
        let inner = self.inner.lock();
        let Some(placed) = inner.placed(unit) else {
            return;
        };
        let view = placed.image.view();
        for at in jumps_of(view.code, view.relocs().flatten()) {
            self.codes[level(placed.ctx)].store_byte(placed.at + at, INT3);
        }
    }

    /// Puts the jump back, if there was one at the `int3` that a vCPU has come to at this address. It goes on there.
    ///
    /// # Safety
    ///
    /// As for [`Cache::origin`].
    #[must_use]
    pub unsafe fn pass_jump(&self, host: u64) -> bool {
        const BEFORE: u32 = CALL_NEXT.len() as u32 - 1;
        // SAFETY: the caller's word.
        let Some((slot, level, unit, inside)) = (unsafe { self.left.place(host) }) else {
            return false;
        };
        let code = &self.codes[level];
        // While this vCPU was between the two, another may have had the call stopped at.
        let byte = |inside| self.stops.behind(slot, inside, code, unit + inside);
        // An instruction may end as that call is written, as the store of a 0 to some places of the state does, and one of the others may
        // stand behind it. Their list says what belongs there.
        let is_jump = inside >= BEFORE
            && matches!(byte(inside), INT3 | JMP)
            && (0..BEFORE).all(|n| byte(inside - BEFORE + n) == CALL_NEXT[n as usize]);
        if is_jump {
            code.store_byte(unit + inside, JMP);
        }
        is_jump
    }

    /// The same for every unit that there is, but for the words, which nobody gives.
    #[must_use]
    pub fn look_over_all(&self, addresses: &dyn Addresses) -> Option<(Key, Flaw)> {
        let inner = self.inner.lock();
        (0..inner.placed.len() as u32).find_map(|slot| {
            let key = inner.placed.get(slot)?.key();
            Some((key, inner.flaw_in_memory(slot, addresses)?))
        })
    }

    /// A vCPU, and the number of a run whose mark it has though it hasn't found the run, or the other way round, or that nobody would
    /// take from it: a number is given to other runs, and what a vCPU has must not outlive the run that it was for. All vCPUs are in
    /// no code, and in the cache nobody is.
    #[must_use]
    pub fn look_over_marks(&self) -> Option<(usize, u32)> {
        self.runs.as_ref()?.wrong_mark()
    }

    /// Looks at some entries of a context's lookup table, and at the next ones with each `turn`.
    #[must_use]
    pub fn look_over_table(&self, ctx: Ctx, turn: usize) -> Option<Flaw> {
        let inner = self.inner.lock();
        let lookup = inner.lookups.iter().find(|lookup| lookup.ctx == ctx)?;
        let (level, len) = (level(ctx), size_of::<crate::Entry>() as u32);
        let count = inner.table_len / len;
        let first = (turn as u32).wrapping_mul(ENTRIES) % count;
        (first..count.min(first + ENTRIES)).find_map(|n| {
            let entry = inner.tables[level].area.entry(lookup.at + n * len);
            let flaw = Flaw::Entry {
                pc: entry.pc,
                host: entry.host,
            };
            (entry.host != 0 && !inner.leads_to(ctx, entry.pc, entry.host)).then_some(flaw)
        })
    }
}

impl Inner {
    fn id(&self, slot: u32) -> UnitId {
        let generation = self.placed.generation(slot);
        UnitId { slot, generation }
    }

    fn one_of(&self, key: &Key, turn: usize) -> Option<u32> {
        let starts = self.pages.get(key)?.starts.entries();
        let count = starts.all().count().max(1);
        Some(starts.all().nth(turn % count)?.slot)
    }

    /// Whether a host address is the way for whoever comes from elsewhere to an ARM address, in a page that is awake.
    fn leads_to(&self, ctx: Ctx, pc: u64, host: u64) -> bool {
        let area = &self.code[level(ctx)].area;
        let mut leads = false;
        self.records.with_address(ctx, pc, |_, _, key| {
            let Some(page) = self.pages.get(key).filter(|page| !page.asleep) else {
                return;
            };
            let word = ((pc - key.va_page) / 4) as u32;
            let mut regions = page.regions.iter();
            leads |= regions.any(|&slot| self.is_way_to_region(slot, pc, host));
            leads |= page.starts.entries().of(word).any(|start| {
                let way = start.way();
                let at = way.unwrap_or_else(|Gate(gate)| gate);
                page.number.is_some() == way.is_err() && area.run(at) == host
            });
        });
        leads
    }

    fn flaw<'a>(
        &self,
        slot: u32,
        addresses: &dyn Addresses,
        words: impl FnOnce(&Key) -> &'a [u32],
    ) -> Option<Flaw> {
        self.flaw_in_memory(slot, addresses).or_else(|| {
            let unit = self.placed.of(slot);
            let is_awake = self.pages.get(&unit.key()).is_some_and(|page| !page.asleep);
            let is_known = self.changed.contains_key(&unit.frame);
            // A region has words of other pages as well.
            let is_asked =
                self.placed[slot].is_live() && is_awake && !is_known && unit.region().is_none();
            if !is_asked {
                return None;
            }
            let words = words(&unit.key());
            if unit.notes().source.is_of(words) {
                return None;
            }
            let mut lines = [0; 4];
            for (at, was) in unit.image.view().words() {
                if words.get(at as usize) != Some(&was) {
                    lines[at as usize / LINE / 64] |= 1 << (at as usize / LINE % 64);
                }
            }
            let since = Moment(unit.since.load(Ordering::Relaxed));
            Some(Flaw::Words(Other { since, lines }))
        })
    }

    fn flaw_in_memory(&self, slot: u32, addresses: &dyn Addresses) -> Option<Flaw> {
        self.flaw_in_code(slot, addresses)
            .or_else(|| self.flaw_in_exits(slot))
            .or_else(|| self.flaw_in_gates(slot))
    }

    fn flaw_in_code(&self, slot: u32, addresses: &dyn Addresses) -> Option<Flaw> {
        let unit = self.placed.of(slot);
        let area = &self.code[level(unit.ctx)].area;
        let view = unit.image.view();
        let is = area.bytes(unit.at, view.code.len());
        let mut was = view.code.to_vec();
        let mut put = |at: u32, bytes: &[u8]| {
            was[at as usize..][..bytes.len()].copy_from_slice(bytes);
        };
        for reloc in view.relocs().flatten() {
            let (at, to) = match reloc {
                Reloc::GuestPc { at, add } => {
                    let pc = unit.va_page().wrapping_add_signed(add);
                    put(at, &pc.to_le_bytes());
                    continue;
                }
                Reloc::Stub { at, id } => (at, addresses.stub(id, unit.ctx)),
                Reloc::Known { at, id } => (at, addresses.known(id, unit.ctx)),
                // As those of exits: where it leads is looked at with them.
                Reloc::Site { at } => {
                    put(at, &is[at as usize..][..4]);
                    continue;
                }
            };
            if let Some(to) = to.and_then(|to| displacement(area.run(unit.at + at), to)) {
                put(at, &to.to_le_bytes());
            }
        }
        let stops = self.stops.of(slot);
        let stops = stops.iter().flatten().map(|stop| stop.host());
        for host in stops.chain(jumps_of(view.code, view.relocs().flatten())) {
            if is[host as usize] == INT3 {
                put(host, &[INT3]);
            }
        }
        for way in view.exits() {
            let at = way.host + 1;
            put(at, &is[at as usize..][..4]);
        }
        let at = is.iter().zip(&was).position(|(is, was)| is != was)?;
        Some(Flaw::Code {
            at: at as u32,
            is: is[at],
            was: was[at],
        })
    }

    fn flaw_in_exits(&self, slot: u32) -> Option<Flaw> {
        if !self.placed[slot].is_live() {
            // Its exits lead where they did. Whoever is in it still has not been quiet since, so what is there stays too.
            return None;
        }
        let unit = self.placed.of(slot);
        let level = level(unit.ctx);
        let area = &self.code[level].area;
        let guessed = match self.guesses_in_memory(slot) {
            Ok(guessed) => guessed,
            Err(host) => return Some(Flaw::Branch { host }),
        };
        let ways = unit.image.view().exits();
        let ways = ways.map(|way| (unit.at + way.host + 1, unit.address(way.word)));
        let mut exits = self.exits_of(slot).zip(ways.chain(guessed));
        exits.find_map(|(exit, (at, pc))| {
            let distance = i64::from(area.load(at).cast_signed());
            let host = area.run(at + 4).wrapping_add_signed(distance);
            let is_own =
                displacement_of(area, exit) == at && unit.address(word_of(area, exit)) == pc;
            let asks = host == area.run(exit - EXIT_CALL);
            let leads = || {
                let (link, unit) = (self.link_of(level, exit)?, unit);
                let to = link.to();
                if self.placed.of(to).region().is_some() {
                    return Some(self.is_way_to_region(to, pc, host));
                }
                let (code, target) = (self.host_at(to, pc)?, self.placed.of(to));
                let page = self.pages.get(&target.key())?;
                let is_same = target.key() == unit.key();
                if page.asleep && !is_same || target.ctx != unit.ctx {
                    return None;
                }
                let is_straight = is_same
                    || self.placed.run(to) == self.placed.run(slot)
                    || page.number.is_none();
                let goes_straight = host == code;
                let word = ((pc - target.va_page()) / 4) as u32;
                let mut its = page
                    .starts
                    .entries()
                    .of(word)
                    .filter(|start| start.slot == to);
                let is_way =
                    |start: &Start| start.way().is_err_and(|Gate(gate)| host == area.run(gate));
                let goes_by_gate = its.any(is_way);
                let is_listed = link.is_straight() == goes_straight;
                Some(is_listed && (goes_straight && is_straight || goes_by_gate))
            };
            let is_right = is_own && (asks || leads() == Some(true));
            (!is_right).then_some(Flaw::Exit { pc, host })
        })
    }

    fn flaw_in_gates(&self, slot: u32) -> Option<Flaw> {
        let unit = self.placed.of(slot);
        let level = level(unit.ctx);
        if let Some(region) = unit.region() {
            let is_right = !self.placed[slot].is_live() || self.is_gate_right(slot) == Some(true);
            let (pc, host) = (region.pc, self.way_to_region(slot));
            return (!is_right).then_some(Flaw::Gate { pc, host });
        }
        let (area, page) = (&self.code[level].area, self.pages.get(&unit.key())?);
        let view = unit.image.view();
        let starts = page.starts.entries();
        starts
            .all()
            .filter(|start| start.slot == slot)
            .find_map(|start| {
                let pc = unit.key().pc(start.word());
                let entry = view.entries().find(|entry| entry.word == start.word());
                let host = entry.map(|entry| unit.at + entry.host);
                let is_right = |host: u32| {
                    let Err(Gate(gate)) = start.way() else {
                        return Some(start.way() == Ok(host));
                    };
                    let its = self.gates[level]?;
                    let flag = its.marks + page.number?;
                    if gate == unit.at - FRONT_GATE_LEN {
                        let shut = unit.at - FRONT + self.memory_of(slot).1 - SHUT_LEN;
                        let (front, end) =
                            front_gate(area.run(unit.at), flag, pc, area.run(shut), its.walk);
                        let is_whole = area.bytes(gate, front.len()) == front;
                        return Some(
                            host == unit.at && is_whole && area.bytes(shut, end.len()) == end,
                        );
                    }
                    let made = gate_to(area.run(gate), area.run(host), flag, pc, its.walk);
                    Some(area.bytes(gate, made.len()) == made)
                };
                // One that is asleep still has the number of before, and gets another one as it wakes.
                let is_same = page.asleep || page.number == self.placed.run(slot);
                let is_right = is_same && host.and_then(is_right) == Some(true);
                let at = start.way().unwrap_or_else(|Gate(gate)| gate);
                let host = area.run(at);
                (!is_right).then_some(Flaw::Gate { pc, host })
            })
    }
}
