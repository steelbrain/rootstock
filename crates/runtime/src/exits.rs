//! What the cache has said of the places where the vCPU left its units. Nearly all ways out come from few places, and to
//! tell from a unit's rows and maps where ARM's registers are there takes thousands of instructions.
//!
//! An answer is good for as long as its unit is there, which its generation says, and for the plan alone that it was made
//! with, which is why the plan is in here. A unit that goes to another address with its page keeps its generation, so where
//! it is is asked each time.
//!
//! This is a hot path: only a place that is new, or lost its own to others, takes the allocator.

use alloc::boxed::Box;

use cache::{Cache, Origin};
use regret::Bound;
use state::Plan;
use unit::FlagsAt;

use crate::registers::Moves;

/// A place where the vCPU left a unit.
pub(crate) struct Exit {
    host: u64,
    pub(crate) origin: Origin,
    /// Where the registers are there.
    pub(crate) moves: Moves,
    /// The way on once the runtime has done the instruction by hand, from the first time on.
    pub(crate) behind: Option<Behind>,
    /// The instruction's word, if the unit doesn't have it and it was the unit's for sure: [`crate::Runtime::word`].
    pub(crate) word: Option<u32>,
}

/// Where a unit goes on behind an instruction that the runtime has done.
pub(crate) enum Behind {
    /// Not in this unit, or not alone.
    Elsewhere,
    Row(Box<RowStart>),
}

/// The start of a row, and where it has the registers and flags.
pub(crate) struct RowStart {
    pub(crate) start: u64,
    pub(crate) flags: FlagsAt,
    pub(crate) moves: Moves,
}

/// How many places have the same address here.
const WAYS: usize = 2;
/// A power of two. A kernel at work has some 50 places that it leaves again and again.
const SETS: usize = 128;

type Set = [Option<Box<Exit>>; WAYS];

pub(crate) struct Exits<'a> {
    pub(crate) plan: &'a Plan,
    /// Where units meet.
    pub(crate) between: Moves,
    /// The one used last is the first of its set.
    kept: Box<[Set]>,
}

impl<'a> Exits<'a> {
    pub(crate) fn new(plan: &'a Plan) -> Exits<'a> {
        Exits {
            plan,
            between: Moves::of(&cache::Homes::of(&plan.map)),
            kept: (0..SETS).map(|_| Set::default()).collect(),
        }
    }

    /// Of one vCPU's own.
    fn name(&self, host: u64) -> u64 {
        regret::hash(&[self.kept.as_ptr().addr() as u64, host])
    }

    fn set(&mut self, host: u64) -> &mut Set {
        &mut self.kept[(host ^ host >> 7 ^ host >> 14) as usize % SETS]
    }

    /// What the code at `host` was made from, which this vCPU just left. `None`: no unit's own code is there. It is to be
    /// given back with [`Exits::keep`], or is forgotten.
    ///
    /// # Safety
    ///
    /// That of [`Cache::origin`].
    pub(crate) unsafe fn at(&mut self, cache: &Cache, host: u64) -> Option<Box<Exit>> {
        let set = self.set(host);
        let its = |exit: &Option<Box<Exit>>| exit.as_ref().is_some_and(|exit| exit.host == host);
        if let Some(way) = set.iter().position(its)
            && let Some(mut exit) = set[way].take()
        {
            let origin = &mut exit.origin;
            // SAFETY: the caller's word.
            if let Some(now) = unsafe { cache.still(origin.unit, origin.row.word) } {
                (origin.key, origin.pc) = now;
                if cfg!(debug_assertions) {
                    // SAFETY: as above.
                    let now = unsafe { cache.origin(host) };
                    // Somebody may drop it at any moment, and it has another number then.
                    let unit = origin.unit;
                    assert_eq!(
                        now.map(|now| Origin { unit, ..now }).as_ref(),
                        Some(&*origin)
                    );
                }
                return Some(exit);
            }
        }
        let since = regret::now();
        // SAFETY: as above.
        let origin = unsafe { cache.origin(host) }?;
        let exit = Box::new(Exit {
            host,
            moves: self.moves(&origin),
            origin,
            behind: None,
            word: None,
        });
        regret::needed(Bound::Exits, self.name(host)).took(since);
        Some(exit)
    }

    pub(crate) fn keep(&mut self, exit: Box<Exit>) {
        let set = self.set(exit.host);
        if set[0].is_some() {
            set.rotate_right(1);
        }
        let old = set[0].replace(exit);
        if let Some(old) = old {
            regret::thrown(Bound::Exits, self.name(old.host));
        }
    }

    /// Where the registers are at the start of a row.
    pub(crate) fn moves(&self, origin: &Origin) -> Moves {
        origin
            .map
            .as_ref()
            .map_or_else(|| self.between.clone(), Moves::of)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use cache::{Asked, Image, Key, Level, Mapping, Moment, UnitId};
    use state::Features;
    use unit::{Ctx, EntryPoint, Home, MapId, Row, SpaceId, Unit};

    use super::*;
    use crate::tests::{Stubs, area};

    struct Bench {
        cache: Cache,
        stubs: Stubs,
        plan: Plan,
    }

    fn bench() -> Bench {
        let level = || Level {
            code: area(4096),
            tables: area(4096),
        };
        let (user, kernel) = (level(), level());
        let stubs = Stubs(user.code.start() - 64);
        Bench {
            cache: Cache::new(user, kernel, 1, 16),
            stubs,
            plan: Plan::new(Features::default()),
        }
    }

    const fn key(frame: u64, va_page: u64) -> Key {
        Key {
            frame,
            va_page,
            ctx: Ctx(0),
        }
    }

    /// For a vCPU whose tables lead to every page.
    fn all(pages: &mut [Asked]) {
        pages
            .iter_mut()
            .for_each(|page| page.found = Some(Mapping::PAGE));
    }

    impl Bench {
        /// The code of two instructions. Where the first begins, X5 is in the register `x`; the second begins where units
        /// meet.
        fn place(&self, key: Key, word: u32, x: u8) -> u64 {
            let mut map = self.plan.map.clone();
            map.x[5] = Home::Reg(x);
            let row = Row {
                host: 0,
                word,
                len: 1,
                flags: FlagsAt::Saved,
                map: MapId(1),
                commit: 1,
                enter: false,
            };
            let second = Row {
                host: 8,
                word: word + 1,
                map: MapId::PLAN,
                ..row
            };
            let unit = Unit {
                code: vec![0x90; 16],
                used: core::iter::once(word..word + 2).collect(),
                entries: vec![EntryPoint { word, host: 0 }],
                side: vec![row, second],
                maps: vec![map],
                ..Unit::default()
            };
            let image = Image::new(&unit, &[7; 4096]).unwrap();
            let now = self.cache.now();
            let placed = self.cache.place(key, now, None, &image, &self.stubs);
            placed.unwrap().1
        }

        /// Asks for a place, which has to be as the cache says it. Where the answer is kept, and its unit.
        fn ask(&self, exits: &mut Exits<'_>, host: u64) -> (*const Exit, UnitId) {
            // SAFETY: this thread alone uses the cache.
            let now = unsafe { self.cache.origin(host) }.unwrap();
            // SAFETY: as above.
            let exit = unsafe { exits.at(&self.cache, host) }.unwrap();
            assert_eq!(exit.origin, now);
            let map = now.map.unwrap_or(cache::Homes::of(&exits.plan.map));
            assert_eq!(exit.moves, Moves::of(&map));
            let kept = (&raw const *exit, now.unit);
            exits.keep(exit);
            kept
        }
    }

    #[test]
    fn a_place_that_is_left_again_is_told_as_the_cache_would() {
        let b = bench();
        let mut exits = Exits::new(&b.plan);
        let places: Vec<u64> = (0..64)
            .flat_map(|n| {
                let first = b.place(key(2, 0x8000), n * 2, n as u8 % 2);
                (0..16).map(move |at| first + at)
            })
            .collect();
        // Many have the same place here, and each time others are lost.
        for _ in 0..3 {
            for &host in &places {
                assert_eq!(b.ask(&mut exits, host), b.ask(&mut exits, host));
            }
        }
        let again = |&&host: &&u64| regret::needed(Bound::Exits, exits.name(host)).is_known();
        let lost = places.iter().filter(again).count();
        assert_eq!(lost != 0, regret::ON);
        let host = places[0];
        // SAFETY: no unit is there.
        let none = unsafe { exits.at(&b.cache, host - 64) };
        assert!(none.is_none());
    }

    #[test]
    fn what_was_kept_of_a_unit_that_is_gone_is_said_of_no_other_in_its_place() {
        let b = bench();
        let mut exits = Exits::new(&b.plan);
        let host = b.place(key(2, 0x8000), 0, 0);
        let (_, first) = b.ask(&mut exits, host);
        let moment = b.cache.drop_frame(2);
        // The vCPU is in it still, and nobody has its place yet.
        let (_, dropped) = b.ask(&mut exits, host);
        assert_ne!(first, dropped);
        b.cache.quiet(0);
        assert!(b.cache.passed(moment));
        let there = (3..200).any(|frame| {
            let _: Moment = b.cache.make_room(&key(2, 0x8000), 0, 0, &mut || false);
            b.cache.quiet(0);
            b.place(key(frame, frame << 14), 4, 1) == host
        });
        assert!(there, "nobody has its place");
        let (_, other) = b.ask(&mut exits, host);
        assert!(![first, dropped].contains(&other));
    }

    #[test]
    fn what_is_kept_goes_to_another_address_with_its_page() {
        let b = bench();
        let mut exits = Exits::new(&b.plan);
        let (old, new) = (key(2, 0x8000), key(2, 0x14000));
        let host = b.place(old, 0, 0);
        let find = |key| b.cache.find(0, &key, 0, b.cache.now(), all);
        assert!(find(old).is_some());
        let everything = SpaceId(0)..=SpaceId(u32::MAX);
        let _: Moment = b.cache.forget(None, everything, 0..=u64::MAX);
        b.ask(&mut exits, host);
        b.cache.quiet(0);
        let kept = b.ask(&mut exits, host);
        assert_eq!(find(new).map(|found| found.host), Some(host));
        assert_eq!(b.ask(&mut exits, host), kept);
    }

    #[test]
    fn each_plan_has_its_own_answers() {
        let b = bench();
        let other = Plan::for_macos(Features::default());
        let [mut one, mut two] = [&b.plan, &other].map(Exits::new);
        // Its second instruction begins where units meet, which the plan says.
        let host = b.place(key(2, 0x8000), 0, 0) + 8;
        for _ in 0..2 {
            b.ask(&mut one, host);
            b.ask(&mut two, host);
        }
        assert_ne!(one.between, two.between);
    }
}
