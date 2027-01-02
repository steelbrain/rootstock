//! Who waits for which lock, for how long, and who had it. A lock's word has who holds it, so whoever waits knows that, and nobody has to do anything
//! else for it who finds the lock free.
//!
//! What a wait [came to](Waited) is for whoever has the lock to make something of, in every build. With the feature `counts` the word has the
//! place in the program that took the lock too, and all waits of one place for another are counted here. Without it the place that waits says
//! which lock it was: a page that a program misses takes over a hundred, and a hundred instructions more if each has its place.
use core::fmt;
use core::panic::Location;
use core::ptr::{from_ref, with_exposed_provenance};
use core::sync::atomic::{AtomicU64, Ordering::*};

/// A place in the program: the lowest half of the address of what the compiler says of it. The program is far smaller than what that tells apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place(u32);

impl Place {
    /// None at all.
    pub const NOWHERE: Place = Place(0);

    /// Where this is called.
    #[track_caller]
    #[inline(always)]
    #[must_use]
    pub fn here() -> Place {
        Place(from_ref(Location::caller()).expose_provenance() as u32)
    }

    /// Its file and line. `None`: it is [nowhere](Place::NOWHERE).
    #[must_use]
    pub fn location(self) -> Option<&'static Location<'static>> {
        if self == Place::NOWHERE {
            return None;
        }
        // The other half is that of any other place, or one more or less.
        let near = from_ref(Location::caller()).addr();
        let distance = self.0.wrapping_sub(near as u32).cast_signed();
        let at = near.wrapping_add_signed(distance as isize);
        // SAFETY: `here` alone makes one, of a reference that lives for ever. The program has not moved since: it does so before there is a
        // second vCPU, and whoever is alone waits for no lock.
        unsafe { with_exposed_provenance::<Location<'static>>(at).as_ref() }
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.location() {
            Some(its) => its.fmt(f),
            None => f.write_str("a place that this build doesn't know"),
        }
    }
}

/// The word of a lock: who has it, and with the feature `counts` where that one took it; or 0.
pub struct Held(AtomicU64);

/// Who has a lock.
#[derive(Clone, Copy, Debug)]
pub struct Holder {
    /// What he goes by, which is not 0.
    pub name: u32,
    /// Nowhere without the feature `counts`.
    pub place: Place,
}

/// The name of whoever has none of his own, as several may.
pub const ANYBODY: u32 = u32::MAX;

impl Holder {
    /// Whoever waits by that name doesn't wait for himself. He would do so for ever, without a word, and everybody else who comes for the lock with him.
    ///
    /// # Panics
    /// If he does, with both places.
    #[track_caller]
    #[inline]
    pub fn is_another_than(&self, me: u32) {
        assert!(
            self.name != me || me == ANYBODY,
            "{me} waits at {} for a lock that he has himself, and took at {}",
            Location::caller(),
            self.place
        );
    }
}

impl Held {
    #[must_use]
    #[expect(clippy::new_without_default, reason = "a lock is made in a constant")]
    pub const fn new() -> Held {
        Held(AtomicU64::new(0))
    }

    /// Whether `name` has it now.
    #[cfg_attr(any(test, feature = "counts"), track_caller)]
    #[inline(always)]
    pub fn take(&self, name: u32) -> bool {
        let place = if cfg!(any(test, feature = "counts")) {
            Place::here()
        } else {
            Place::NOWHERE
        };
        let word = u64::from(place.0) << 32 | u64::from(name);
        self.0.compare_exchange(0, word, Acquire, Relaxed).is_ok()
    }

    /// Whoever has it gives it back.
    #[inline(always)]
    pub fn give(&self) {
        self.0.store(0, Release);
    }

    /// Who has it at this moment.
    #[inline(always)]
    #[must_use]
    pub fn holder(&self) -> Option<Holder> {
        let word = self.0.load(Relaxed);
        (word != 0).then_some(Holder {
            name: word as u32,
            place: Place((word >> 32) as u32),
        })
    }
}

/// A wait that goes on.
#[must_use]
pub struct Wait {
    here: Place,
    since: u64,
    /// Who has the lock, and since when.
    now: (Place, u64),
    /// Who had it for longest before, and for how long.
    longest: (Place, u64),
}

/// What a wait came to.
#[derive(Clone, Copy, Debug)]
pub struct Waited {
    /// When it began and when it was over, by the CPU's clock. Both are 0 on a CPU whose clock this doesn't know.
    pub since: u64,
    pub until: u64,
    /// The place that had the lock for longest meanwhile. Where nobody knows it, the one that waited.
    pub holder: Place,
}

impl Wait {
    /// The caller begins to wait for a lock.
    #[track_caller]
    #[inline]
    pub fn begins() -> Wait {
        let since = clock();
        Wait {
            here: Place::here(),
            since,
            now: (Place::NOWHERE, since),
            longest: (Place::NOWHERE, 0),
        }
    }

    /// This one has the lock at this moment.
    #[inline]
    pub fn sees(&mut self, holder: &Holder) {
        let place = match holder.place {
            Place::NOWHERE => self.here,
            place => place,
        };
        if self.now.0 == Place::NOWHERE {
            // Whoever has it when the wait begins may well have had it before.
            self.now.0 = place;
        } else if self.now.0 != place {
            self.turns_to(place, clock());
        }
    }

    fn turns_to(&mut self, next: Place, at: u64) {
        let (place, since) = core::mem::replace(&mut self.now, (next, at));
        let took = at.wrapping_sub(since);
        if self.longest.0 == Place::NOWHERE || took > self.longest.1 {
            self.longest = (place, took);
        }
    }

    /// It is over.
    #[inline]
    pub fn ends(mut self) -> Waited {
        let until = clock();
        self.turns_to(Place::NOWHERE, until);
        let waited = Waited {
            since: self.since,
            until,
            holder: self.longest.0,
        };
        #[cfg(any(test, feature = "counts"))]
        note(self.here, &waited);
        waited
    }
}

/// Cycles of the CPU's clock, or 0 where this has none.
#[must_use]
pub fn clock() -> u64 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: every x86-64 CPU has it, and the monitor lets no code turn it off.
    let now = unsafe { core::arch::x86_64::_rdtsc() };
    #[cfg(not(target_arch = "x86_64"))]
    let now = 0;
    now
}

/// The longest of some waits, with where and when, for whoever asks now and then.
pub struct Longest {
    /// How long in the upper half, in steps of [`STEP`] cycles, and the [`Place`].
    word: AtomicU64,
    until: AtomicU64,
}

/// 2^32 of these are a quarter of an hour at the least.
const STEP: u32 = 10;

impl Longest {
    #[must_use]
    #[expect(clippy::new_without_default, reason = "it is in a static")]
    pub const fn new() -> Longest {
        Longest {
            word: AtomicU64::new(0),
            until: AtomicU64::new(0),
        }
    }

    /// One of so many cycles is over, or goes on still.
    pub fn note(&self, cycles: u64, holder: Place, until: u64) {
        let steps = (cycles >> STEP).min(u32::MAX.into());
        let word = steps << 32 | u64::from(holder.0);
        if word > self.word.load(Relaxed) && word > self.word.fetch_max(word, Relaxed) {
            // Two that are the longest within a moment of each other may leave the time of the other one.
            self.until.store(until, Relaxed);
        }
    }

    /// How many cycles the longest took so far, and where the lock was held.
    #[must_use]
    pub fn so_far(&self) -> (u64, Place) {
        let word = self.word.load(Relaxed);
        (word >> 32 << STEP, Place(word as u32))
    }

    /// The same, and when it was over. It begins anew.
    pub fn take(&self) -> (u64, Place, u64) {
        let word = self.word.swap(0, Relaxed);
        let until = self.until.load(Relaxed);
        (word >> 32 << STEP, Place(word as u32), until)
    }
}

/// All waits of one place for another one.
struct Row {
    /// The two places, or 0.
    name: AtomicU64,
    times: AtomicU64,
    cycles: AtomicU64,
    #[cfg(any(test, feature = "counts"))]
    longest: AtomicU64,
}

/// More pairs than have been met: 1,024 rows were full in each counted start of macOS that had some use.
#[cfg(any(test, feature = "counts"))]
static ROWS: [Row; 1 << 12] = [const { Row::new() }; 1 << 12];

/// So many rows are looked at for a pair, as whoever notes a wait mostly has the lock by then: others wait for this.
const LOOKS: usize = 16;

impl Row {
    const fn new() -> Row {
        Row {
            name: AtomicU64::new(0),
            times: AtomicU64::new(0),
            cycles: AtomicU64::new(0),
            #[cfg(any(test, feature = "counts"))]
            longest: AtomicU64::new(0),
        }
    }

    fn is_for(&self, name: u64) -> bool {
        // Nearly always it is there, and then the row's line isn't taken from the other CPUs for this.
        let its = self.name.load(Relaxed);
        if its != 0 {
            return its == name;
        }
        let taken = self.name.compare_exchange(0, name, Relaxed, Relaxed);
        taken.map_or_else(|its| its == name, |_| true)
    }

    fn note(&self, cycles: u64) {
        self.times.fetch_add(1, Relaxed);
        self.cycles.fetch_add(cycles, Relaxed);
    }
}

/// All waits since they were last told of, by the place that had the lock for longest meanwhile. Whoever has waited has time for this.
pub struct Holders([Row; 1 << 7]);

/// What the waits for one place came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sum {
    pub holder: Place,
    pub times: u64,
    pub cycles: u64,
}

impl Holders {
    #[must_use]
    #[expect(clippy::new_without_default, reason = "it is in a static")]
    pub const fn new() -> Holders {
        Holders([const { Row::new() }; 1 << 7])
    }

    pub fn note(&self, holder: Place, cycles: u64) {
        row_for(&self.0, (Place::NOWHERE, holder)).note(cycles);
    }

    /// Those that were waited for the most, the first of them first. All begin anew.
    pub fn take<const MOST: usize>(&self) -> impl Iterator<Item = Sum> + use<MOST> {
        let mut most = [None::<Sum>; MOST];
        for row in &self.0 {
            let mut next = Some(Sum {
                holder: Place(row.name.load(Relaxed) as u32),
                times: row.times.swap(0, Relaxed),
                cycles: row.cycles.swap(0, Relaxed),
            });
            for its in &mut most {
                if next.map(|sum| sum.cycles) > its.map(|sum| sum.cycles) {
                    core::mem::swap(its, &mut next);
                }
            }
        }
        most.into_iter().flatten().filter(|sum| sum.times > 0)
    }
}

/// For so many ns a place may have a lock that others want, and never for longer in work that nobody waits for.
#[cfg(any(test, feature = "counts"))]
pub const LONG: u64 = 50_000;

/// How long the locks were held that one place took.
#[cfg(any(test, feature = "counts"))]
struct Holds {
    /// The ns are in its cycles.
    all: Row,
    long: AtomicU64,
    /// How many of all, and of the long ones, were in spare work.
    spare: [AtomicU64; 2],
}

#[cfg(any(test, feature = "counts"))]
static HOLDS: [Holds; 1 << 8] = [const {
    Holds {
        all: Row::new(),
        long: AtomicU64::new(0),
        spare: [const { AtomicU64::new(0) }; 2],
    }
}; 1 << 8];

/// A lock that was taken at `place` is given back after so many ns, in work that nobody waits for or other.
#[cfg(any(test, feature = "counts"))]
pub fn had(place: Place, ns: u64, is_spare: bool) {
    let name = u64::from(place.0);
    let last = HOLDS.len() - 1;
    let first = crate::hash(&[name]) as usize % last;
    let mut some = (HOLDS[first..last].iter().chain(&HOLDS[..first])).take(LOOKS);
    let its = (some.find(|its| its.all.is_for(name))).unwrap_or(&HOLDS[last]);
    its.all.note(ns);
    its.all.longest.fetch_max(ns, Relaxed);
    let is_long = u64::from(ns > LONG);
    its.long.fetch_add(is_long, Relaxed);
    if is_spare {
        its.spare[0].fetch_add(1, Relaxed);
        its.spare[1].fetch_add(is_long, Relaxed);
    }
}

/// What the holds of one place came to, in ns.
#[cfg(any(test, feature = "counts"))]
#[derive(Clone, Copy, Debug)]
pub struct Had {
    /// `None`: these found no row.
    pub place: Option<&'static Location<'static>>,
    pub times: u64,
    /// How many of them were longer than [`LONG`].
    pub long: u64,
    /// How many of all, and of the long ones, were in work that nobody waits for.
    pub spare: [u64; 2],
    pub ns: u64,
    pub longest: u64,
}

/// Each place that took a lock, in no order.
#[cfg(any(test, feature = "counts"))]
pub fn holds() -> impl Iterator<Item = Had> {
    let met = HOLDS.iter().filter(|its| its.all.times.load(Relaxed) > 0);
    met.map(|its| Had {
        place: Place(its.all.name.load(Relaxed) as u32).location(),
        times: its.all.times.load(Relaxed),
        long: its.long.load(Relaxed),
        spare: its.spare.each_ref().map(|all| all.load(Relaxed)),
        ns: its.all.cycles.load(Relaxed),
        longest: its.all.longest.load(Relaxed),
    })
}

#[cfg(any(test, feature = "counts"))]
fn note(here: Place, waited: &Waited) {
    let row = row_for(&ROWS, (here, waited.holder));
    let cycles = waited.until.wrapping_sub(waited.since);
    row.note(cycles);
    row.longest.fetch_max(cycles, Relaxed);
}

fn row_for(rows: &[Row], (here, holder): (Place, Place)) -> &Row {
    let name = u64::from(here.0) << 32 | u64::from(holder.0);
    let last = rows.len() - 1;
    let first = crate::hash(&[name]) as usize % last;
    let mut some = rows[first..last].iter().chain(&rows[..first]).take(LOOKS);
    some.find(|row| row.is_for(name)).unwrap_or(&rows[last])
}

/// What the waits of one place for another one came to, in cycles of the CPU's clock.
#[cfg(any(test, feature = "counts"))]
#[derive(Clone, Copy, Debug)]
pub struct Pair {
    /// Where the lock was asked for. `None`: these are the waits that found no row.
    pub here: Option<&'static Location<'static>>,
    /// The place that had it for longest meanwhile. `None`: nobody was seen with it.
    pub holder: Option<&'static Location<'static>>,
    pub times: u64,
    pub cycles: u64,
    pub longest: u64,
}

/// Each pair of places, in no order.
#[cfg(any(test, feature = "counts"))]
pub fn told() -> impl Iterator<Item = Pair> {
    let rows = ROWS.iter().filter(|row| row.times.load(Relaxed) > 0);
    rows.map(|row| {
        let name = row.name.load(Relaxed);
        Pair {
            here: Place((name >> 32) as u32).location(),
            holder: Place(name as u32).location(),
            times: row.times.load(Relaxed),
            cycles: row.cycles.load(Relaxed),
            longest: row.longest.load(Relaxed),
        }
    })
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

    fn line(place: Place) -> u32 {
        place.location().map_or(0, Location::line)
    }

    #[test]
    fn a_place_in_half_a_word_leads_back_to_its_file_and_line() {
        let here = Place::here();
        let its = here.location().unwrap();
        assert_eq!((its.file(), its.line()), (file!(), line!() - 2));
        assert!(Place::NOWHERE.location().is_none());
    }

    #[test]
    fn the_places_that_were_waited_for_the_most_are_told_once() {
        let holders = Holders::new();
        let places = [(); 3].map(|()| Place::here());
        let far = Place(places[0].0 ^ 0x55_5550);
        for (place, cycles) in [
            (places[0], 5),
            (far, 100),
            (Place::NOWHERE, 7),
            (places[0], 4),
        ] {
            holders.note(place, cycles);
        }
        let sum = |holder, times, cycles| Sum {
            holder,
            times,
            cycles,
        };
        let told: Vec<Sum> = holders.take::<2>().collect();
        assert_eq!(told, [sum(far, 1, 100), sum(places[0], 2, 9)]);
        assert_eq!(holders.take::<2>().count(), 0, "it has begun anew");
        holders.note(far, 1);
        let told: Vec<Sum> = holders.take::<4>().collect();
        assert_eq!(told, [sum(far, 1, 1)]);
    }

    #[test]
    fn a_place_that_has_a_lock_for_long_is_named() {
        let places = [(); 2].map(|()| Place::here());
        let far = Place::here();
        for ns in [10, LONG, LONG + 1, 3 * LONG] {
            had(places[0], ns, ns != LONG);
        }
        had(far, 5, true);
        let its = |its: &Had| its.place.map(|at| (at.file(), at.line()));
        let here = places[0].location().unwrap();
        let all: Vec<Had> = holds().collect();
        let one = all
            .iter()
            .find(|had| its(had) == Some((here.file(), here.line())));
        let one = one.unwrap();
        assert_eq!((one.times, one.long, one.longest), (4, 2, 3 * LONG));
        assert_eq!(one.spare, [3, 2]);
        assert_eq!(one.ns, 10 + 5 * LONG + 1);
    }

    #[test]
    fn a_lock_s_word_says_who_has_it_and_where_it_was_taken() {
        let held = Held::new();
        assert!(held.holder().is_none());
        assert!(held.take(7));
        let at = line!() - 1;
        assert!(!held.take(8), "it has one");
        let holder = held.holder().unwrap();
        assert_eq!((holder.name, line(holder.place)), (7, at));
        held.give();
        assert!(held.holder().is_none() && held.take(u32::MAX));
        assert_eq!(held.holder().unwrap().name, u32::MAX);
    }

    #[test]
    fn a_wait_is_counted_for_the_place_that_waits_and_the_one_that_had_the_lock() {
        let held = Held::new();
        // Another one has it each time, and the same place waits for him: a row of its own.
        let takes: [fn(&Held) -> bool; 2] = [|held| held.take(1), |held| held.take(1)];
        for take in takes {
            assert!(take(&held));
            let line = line(held.holder().unwrap().place);
            for _ in 0..3 {
                let mut wait = Wait::begins();
                wait.sees(&held.holder().unwrap());
                assert_eq!(self::line(wait.ends().holder), line);
            }
            held.give();
        }
        let begins = line!() - 6;
        let own = |its: &Pair| {
            let here = its.here.filter(|here| here.file() == file!());
            here.is_some_and(|here| here.line() == begins)
        };
        let mut rows: Vec<_> = told().filter(own).collect();
        rows.sort_unstable_by_key(|its| its.holder.unwrap().column());
        assert_eq!(rows.iter().map(|its| its.times).collect::<Vec<_>>(), [3, 3]);
        assert!(rows.iter().all(|its| its.longest <= its.cycles));
    }

    /// Of several that had the lock one after the other it says who kept others waiting.
    #[test]
    fn a_wait_for_a_lock_that_has_no_place_names_the_one_that_waits() {
        let mut wait = Wait::begins();
        wait.sees(&Holder {
            name: 7,
            place: Place::NOWHERE,
        });
        assert_eq!(line(wait.ends().holder), line!() - 5);
    }

    /// What is said of `held` as `name` waits for it.
    fn said(held: &Held, name: u32) -> Option<std::string::String> {
        let holder = held.holder().unwrap();
        let said = std::panic::catch_unwind(|| holder.is_another_than(name)).err()?;
        said.downcast_ref::<std::string::String>().cloned()
    }

    #[test]
    fn whoever_waits_for_a_lock_that_he_has_is_told_where_he_took_it() {
        let held = Held::new();
        assert!(held.take(7));
        let taken = line!() - 1;
        assert_eq!(said(&held, 8), None);
        let all = said(&held, 7).unwrap();
        let file = file!();
        assert!(
            all.contains(&std::format!("took at {file}:{taken}:")),
            "{all}"
        );
        assert!(all.contains(&std::format!("7 waits at {file}:")), "{all}");
        held.give();
        // Where nobody has a name yet, one that waits may well wait for another one.
        assert!(held.take(ANYBODY));
        assert_eq!(said(&held, ANYBODY), None);
    }

    #[test]
    fn a_wait_names_who_had_the_lock_for_longest() {
        let mut wait = Wait::begins();
        let places = [Place(8), Place(16), Place(24)];
        wait.now = (places[0], 100);
        wait.turns_to(places[1], 150);
        wait.turns_to(places[2], 950);
        wait.turns_to(Place::NOWHERE, 1000);
        assert_eq!(wait.longest, (places[1], 800));
        let nobody = Wait::begins().ends();
        assert_eq!(nobody.holder, Place::NOWHERE);
    }

    #[test]
    fn the_longest_of_some_is_told_once_with_where_and_when() {
        let longest = Longest::new();
        let steps = |n: u64| n << STEP;
        for (cycles, place, until) in [(3, 5, 10), (9, 6, 20), (9, 5, 30), (4, 9, 40)] {
            longest.note(steps(cycles), Place(place), until);
        }
        assert_eq!(longest.take(), (steps(9), Place(6), 20));
        assert_eq!(longest.take().0, 0);
        longest.note(steps(1), Place(5), 50);
        assert_eq!(longest.take(), (steps(1), Place(5), 50));
        longest.note(u64::MAX, Place(5), 60);
        assert_eq!(longest.take().0, steps(u32::MAX.into()));
    }

    /// A table that was full had each wait go through all of it, by whoever had the lock then.
    #[test]
    fn a_wait_that_finds_no_row_soon_goes_to_the_last_one() {
        let rows = [const { Row::new() }; 4 * LOOKS];
        let is_last = |row: &Row| core::ptr::eq(row, &rows[rows.len() - 1]);
        let pair = (Place(8), Place(16));
        let first = row_for(&rows, pair);
        assert!(!is_last(first));
        assert!(core::ptr::eq(row_for(&rows, pair), first), "it has one");
        // All that are near are others' now, and most of the table is free.
        let name = first.name.load(Relaxed);
        let at = rows.iter().position(|row| core::ptr::eq(row, first));
        let near = (0..LOOKS).map(|n| (at.unwrap() + n) % (rows.len() - 1));
        near.for_each(|n| rows[n].name.store(name ^ 2, Relaxed));
        assert!(is_last(row_for(&rows, pair)));
    }
}
