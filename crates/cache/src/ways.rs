//! Which ways the conditional branches of a page have taken: of those that stay in a unit by its [stops](crate::stops), and of the rest
//! by its exits: each notes when a vCPU comes to it for the first time, and is linked then.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ops::Bound;

use unit::notes::{Notes, Ways, is_conditional};
use unit::{Ctx, Words};

use crate::area::Entries;
use crate::links::{displacement_of, word_of};
use crate::placed::Placed;
use crate::stops::Stop;
use crate::x86::INT3;
use crate::{Cache, Inner, Key, level};
use image::Notes as UnitNotes;

/// The next word, and where a branch leads.
const SIDES: [usize; 2] = [ON, JUMPED];
const ON: usize = 0;
const JUMPED: usize = 1;

/// What the units of a page say of the ways on from its conditional branches.
struct Seen {
    /// It is an exit that a vCPU has come to.
    came: [Words; 2],
    /// It is an exit that none has come to.
    unused: [Words; 2],
    /// Some unit doesn't say.
    unknown: [Words; 2],
    /// It stays in the unit, which has a stop where it leads and has run since it got them.
    inside: [Words; 2],
    /// The exits of the unit that is looked at.
    exits: [Words; 2],
    /// Its stops, and those that no vCPU has come to, in any unit.
    stops: Words,
    left: Words,
    /// Those that one has come to.
    passed: Words,
}

/// Where a conditional branch leads if it jumps.
pub(crate) fn target(at: u32, word: u32) -> Option<u32> {
    // TBZ and TBNZ, or the others.
    let bits = if word >> 25 & 0x3f == 0x1b { 14 } else { 19 };
    let distance = (word << (32 - bits - 5)).cast_signed() >> (32 - bits);
    u32::try_from(at.cast_signed() + distance).ok()
}

/// The words that it goes on with, by [`SIDES`].
fn sides_of(at: u32, word: u32) -> [Option<u32>; 2] {
    [Some(at + 1), target(at, word)]
}

impl Seen {
    const NOTHING: Seen = Seen {
        came: [Words::NONE; 2],
        unused: [Words::NONE; 2],
        unknown: [Words::NONE; 2],
        inside: [Words::NONE; 2],
        exits: [Words::NONE; 2],
        stops: Words::NONE,
        left: Words::NONE,
        passed: Words::NONE,
    };

    /// Adds what a unit says. `stops` are its own, each with whether it is there still.
    fn add(
        &mut self,
        words: &[u32],
        notes: &UnitNotes<'_>,
        exits: impl Iterator<Item = Exit>,
        stops: impl Iterator<Item = (u32, bool)>,
    ) {
        self.exits = [Words::NONE; 2];
        self.stops = Words::NONE;
        let mut has_run = false;
        for (host, is_there) in stops {
            has_run |= !is_there;
            if let Some(row) = notes.side.locate(host) {
                self.stops.add(row.word);
                let to = if is_there {
                    &mut self.left
                } else {
                    &mut self.passed
                };
                to.add(row.word);
            }
        }
        let sides = |word: u32| {
            let its = words.get(word as usize).copied();
            let its = its.filter(|&its| is_conditional(its));
            its.map_or([None; 2], |its| sides_of(word, its))
        };
        for Exit { host, to, came } in exits {
            let (Some(row), Ok(to)) = (notes.side.locate(host), u32::try_from(to)) else {
                continue;
            };
            // Of instructions that are one row, the last is the branch.
            let word = row.word + u32::from(row.len) - 1;
            let sides = sides(word);
            for side in SIDES.into_iter().filter(|&side| sides[side] == Some(to)) {
                self.exits[side].add(word);
                let seen = match came {
                    Some(true) => &mut self.came,
                    Some(false) => &mut self.unused,
                    None => &mut self.unknown,
                };
                seen[side].add(word);
            }
        }
        for row in notes.side.rows() {
            let word = row.word + u32::from(row.len) - 1;
            for (side, to) in sides(word).into_iter().enumerate() {
                let Some(to) = to.filter(|_| !self.exits[side].has(word)) else {
                    continue;
                };
                // That a vCPU came to an exit may be longer ago than the stops are there.
                let seen = if has_run && self.stops.has(to) {
                    &mut self.inside
                } else {
                    &mut self.unknown
                };
                seen[side].add(word);
            }
        }
    }

    /// Whether no vCPU has gone on from a word by this way, which leads `to` there.
    fn is_never(&self, word: u32, side: usize, to: u32) -> bool {
        let is_inside = self.inside[side].has(word);
        !self.came[side].has(word)
            && !self.unknown[side].has(word)
            && (is_inside || self.unused[side].has(word))
            && (!is_inside || self.left.has(to) && !self.passed.has(to))
    }

    /// Whether one has.
    fn has_run(&self, word: u32, side: usize, to: u32) -> bool {
        self.came[side].has(word) || self.inside[side].has(word) && self.passed.has(to)
    }

    /// Adds the ways that have run to `to`. Whether one is new.
    fn tell(&self, words: &[u32], to: &mut Notes) -> bool {
        let mut is_new = false;
        let branches = (0u32..)
            .zip(words)
            .filter(|&(_, &word)| is_conditional(word));
        for (n, (at, &word)) in branches.enumerate() {
            let [Some(on), Some(jumped)] = sides_of(at, word) else {
                continue;
            };
            let sides = [(ON, on), (JUMPED, jumped)];
            let never = sides.map(|(side, to)| self.is_never(at, side, to));
            let ran = sides.map(|(side, to)| self.has_run(at, side, to));
            let known = to.ways(n).unwrap_or_default();
            let known = [known.on, known.jumped];
            // Of one that ran alone somebody has to say that the other one didn't.
            let is_told = |side: usize, other: usize| {
                !ran[side] || ran[other] || never[other] || known[side] || known[other]
            };
            if is_told(ON, JUMPED) && is_told(JUMPED, ON) {
                let ways = Ways {
                    on: ran[ON],
                    jumped: ran[JUMPED],
                };
                is_new |= to.went(n, ways);
            }
        }
        is_new
    }
}

/// Where the jump of an exit is in its unit's code, the word it leads to, and whether a vCPU has come to it, if that is known.
#[derive(Clone, Copy)]
struct Exit {
    host: u32,
    to: i32,
    came: Option<bool>,
}

/// A copy of what a unit says, to go through without the cache's lock: that takes tens of microseconds for a large one, and this is done for
/// nobody who waits.
#[derive(Default)]
struct Said {
    /// Its [`UnitNotes`].
    notes: Vec<u8>,
    exits: Vec<Exit>,
    /// Each with whether it is there still.
    stops: Vec<(u32, bool)>,
}

/// A turn of all pages with units, for whoever has seldom the time to end one: each begins at another page, so that none is always among
/// those that are left. See [`Cache::next_in_turn`].
#[derive(Debug, Default)]
pub struct Round {
    first: Option<Key>,
    last: Option<Key>,
    /// It has come to the end of the cache's order, and went on from the start of that.
    is_over_the_end: bool,
}

impl Round {
    /// One that is to begin.
    #[must_use]
    pub const fn new() -> Round {
        Round {
            first: None,
            last: None,
            is_over_the_end: false,
        }
    }
}

/// Which pages are passed by in a [turn](Round), as nothing was new of them the last times: every second turn, then three of four, and at
/// last seven of eight. By a hash of a page's name, so two may share a place, and one gets the turns of the other.
#[derive(Debug, Default)]
pub struct Rests {
    turn: u32,
    /// How often in a row nothing was new. Empty as long as none is known, or there was no memory for it.
    quiet: Vec<u8>,
}

impl Rests {
    const PLACES: usize = 1 << 16;
    /// The first time says little: many a page has run once by then.
    const FIRST: u8 = 1;
    const MOST: u8 = 3;

    #[must_use]
    pub const fn new() -> Rests {
        Rests {
            turn: 0,
            quiet: Vec::new(),
        }
    }

    fn place(key: &Key) -> usize {
        let of = [key.frame, key.va_page, key.ctx.0.into()];
        let mixed = of.into_iter().fold(0, |all: u64, of| {
            (all ^ of).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        });
        (mixed >> (u64::BITS - Rests::PLACES.ilog2())) as usize
    }

    #[must_use]
    pub fn is_due(&self, key: &Key) -> bool {
        let place = Rests::place(key);
        let quiet = self.quiet.get(place).copied().unwrap_or(0);
        let rests = quiet.saturating_sub(Rests::FIRST).min(Rests::MOST);
        // Not all in the same turn.
        (self.turn.wrapping_add(place as u32)).trailing_zeros() >= rests.into()
    }

    /// Somebody has looked at it.
    pub fn looked(&mut self, key: &Key, is_new: bool) {
        if self.quiet.is_empty() && self.quiet.try_reserve_exact(Rests::PLACES).is_ok() {
            self.quiet.resize(Rests::PLACES, 0);
        }
        if let Some(quiet) = self.quiet.get_mut(Rests::place(key)) {
            *quiet = if is_new { 0 } else { quiet.saturating_add(1) };
        }
    }

    pub const fn next_turn(&mut self) {
        self.turn = self.turn.wrapping_add(1);
    }
}

impl Cache {
    /// The next page of a turn. `None`: all that are there have had it, and the next call begins another one. `number` is to be another one
    /// each time that a turn begins: it says where.
    #[must_use]
    pub fn next_in_turn(&self, turn: &mut Round, number: u64) -> Option<Key> {
        let next = if let Some(last) = &turn.last {
            let next = self.next_page(Some(last));
            if next.is_none() && !turn.is_over_the_end {
                turn.is_over_the_end = true;
                self.next_page(None)
            } else {
                next
            }
        } else {
            turn.first = self.some_page(number);
            turn.first
        };
        turn.last = next.filter(|_| !turn.is_over_the_end || next < turn.first);
        if turn.last.is_none() {
            *turn = Round::new();
        }
        turn.last
    }

    /// The first page in or behind some frame among those that have units.
    fn some_page(&self, number: u64) -> Option<Key> {
        let inner = self.inner.lock();
        let (&first, _) = inner.pages.first_key_value()?;
        let (last, _) = inner.pages.last_key_value()?;
        let from = Key {
            frame: first.frame + number % (last.frame - first.frame + 1),
            va_page: 0,
            ctx: Ctx(0),
        };
        let mut behind = inner.pages.range(from..);
        behind.next().map(|(&key, _)| key)
    }

    /// The next page with units behind this one, in an order of the cache's own: for whoever goes over all of them, a page at a time.
    /// `None`: that was the last.
    #[must_use]
    pub fn next_page(&self, after: Option<&Key>) -> Option<Key> {
        let from = after.map_or(Bound::Unbounded, |&key| Bound::Excluded(key));
        let inner = self.inner.lock();
        let mut behind = inner.pages.range((from, Bound::Unbounded));
        behind.next().map(|(&key, _)| key)
    }

    /// Adds to `to` which ways the conditional branches of a page have taken, as far as its units say. `words` are the page's.
    /// Whether one is new. `breathe` is called every few microseconds, with no lock held.
    pub fn ways(
        &self,
        key: &Key,
        words: &[u32],
        to: &mut Notes,
        breathe: &mut impl FnMut(),
    ) -> bool {
        // Too large for the stack of a monitor.
        let mut seen = Box::new(Seen::NOTHING);
        let mut said = Said::default();
        for slot in self.slots_of(key) {
            breathe();
            let is_there = self.inner.lock().say(key, slot, &self.codes, &mut said);
            if is_there {
                let (exits, stops) = (said.exits.iter().copied(), said.stops.iter().copied());
                seen.add(words, &UnitNotes::of(&said.notes), exits, stops);
            }
        }
        breathe();
        seen.tell(words, to)
    }
}

impl Inner {
    /// The unit in a slot, if it is of that page and can be found.
    pub(crate) fn found(&self, key: &Key, slot: u32) -> Option<&Placed> {
        let unit = self.placed.get(slot).filter(|unit| unit.key() == *key)?;
        self.placed[slot].is_live().then_some(unit)
    }

    /// Copies to `said` what a unit of that page says now. False: it is none any more.
    fn say(&self, key: &Key, slot: u32, codes: &[Entries; 2], said: &mut Said) -> bool {
        let Some(unit) = self.found(key, slot) else {
            return false;
        };
        let level = level(key.ctx);
        let (area, code) = (&self.code[level].area, &codes[level]);
        said.notes.clear();
        said.notes.extend_from_slice(&unit.notes);
        said.exits.clear();
        said.exits.extend(self.own_exits(slot).map(|exit| Exit {
            host: displacement_of(area, exit) - unit.at,
            to: word_of(area, exit),
            came: self.has_come(level, exit),
        }));
        let stops = self.stops.of(slot).unwrap_or_default();
        let is_there = |stop: &Stop| (stop.host(), code.byte(unit.at + stop.host()) == INT3);
        said.stops.clear();
        said.stops.extend(stops.iter().map(is_there));
        true
    }
}
