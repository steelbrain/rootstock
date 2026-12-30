//! When every vCPU has let go of what was dropped, and whether a drop overtook a translation.

use alloc::boxed::Box;
use core::ops::RangeInclusive;
use core::sync::atomic::{AtomicU64, Ordering, fence};

use regret::Bound;

use crate::Key;
use crate::lock::Line;
use crate::orders::step;

/// A point in the order of drops.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Moment(pub u64);

impl Moment {
    /// Before every drop: it has always passed.
    pub(crate) const PAST: Moment = Moment(0);

    /// Past for every vCPU but those that [lost](Moments::lose) a mark: whoever that is has to be quiet since then, and nobody else.
    pub(crate) const MARKED: Moment = Moment(1);
}

/// The clock of drops, and what each vCPU has seen of it.
pub(crate) struct Moments {
    now: Line<AtomicU64>,
    asked: Line<Asked>,
    /// Each vCPU writes its own.
    seen: Box<[Line<Seen>]>,
    /// What each vCPU has to let go of alone. Others write that.
    owed: Box<[Line<Owed>]>,
}

/// Together, as each `dsb` reads both.
struct Asked {
    /// The latest moment that somebody has waited for in [`Moments::behind`].
    awaited: AtomicU64,
    /// The latest moment that somebody would have had [use](Moments::want) of.
    wanted: AtomicU64,
}

struct Seen {
    /// When the vCPU was quiet last, or [`AWAY`].
    quiet: AtomicU64,
    /// How often it has gone into translated code and come out. Odd: it is there, or about to be.
    ways: AtomicU64,
}

struct Owed {
    /// When a mark was last taken from the vCPU while gates read it: until it is quiet since then, it may be in code that it has
    /// no mark for.
    lost: AtomicU64,
    /// The latest of these moments that somebody has waited for.
    awaited: AtomicU64,
}

const AWAY: u64 = u64::MAX;

impl Moments {
    /// Every vCPU starts away.
    pub(crate) fn new(cpus: usize) -> Moments {
        let seen = || Seen {
            quiet: AtomicU64::new(AWAY),
            ways: AtomicU64::new(0),
        };
        let seen = (0..cpus).map(|_| Line(seen())).collect();
        let owed = || Owed {
            lost: AtomicU64::new(Moment::PAST.0),
            awaited: AtomicU64::new(Moment::PAST.0),
        };
        Moments {
            // Not `MARKED`: somebody may wait for the present before the first drop.
            now: Line(AtomicU64::new(Moment::MARKED.0 + 1)),
            asked: Line(Asked {
                awaited: AtomicU64::new(Moment::PAST.0),
                wanted: AtomicU64::new(Moment::PAST.0),
            }),
            seen,
            owed: (0..cpus).map(|_| Line(owed())).collect(),
        }
    }

    pub(crate) fn now(&self) -> Moment {
        step();
        Moment(self.now.0.load(Ordering::SeqCst))
    }

    /// The moment of a drop, whose cuts are all written. What is retired by it takes it under the cache's lock, so that one
    /// comes after the other.
    pub(crate) fn next(&self) -> Moment {
        step();
        fence(Ordering::SeqCst);
        Moment(self.now.0.fetch_add(1, Ordering::SeqCst) + 1)
    }

    pub(crate) fn quiet(&self, cpu: usize) {
        step();
        let now = self.now.0.load(Ordering::SeqCst);
        step();
        self.seen[cpu].0.quiet.store(now, Ordering::SeqCst);
        // Coming from away: either a drop sees this vCPU here, or this vCPU sees its cuts.
        fence(Ordering::SeqCst);
    }

    /// The next moment, whenever it comes: who is quiet since then has been quiet since this call.
    pub(crate) fn coming(&self) -> Moment {
        // As in `next`: whoever is quiet after a moment that this doesn't see yet finds what was written before this call.
        fence(Ordering::SeqCst);
        step();
        Moment(self.now.0.load(Ordering::SeqCst) + 1)
    }

    pub(crate) fn away(&self, cpu: usize) {
        step();
        self.seen[cpu].0.quiet.store(AWAY, Ordering::SeqCst);
    }

    pub(crate) fn is_away(&self, cpu: usize) -> bool {
        self.seen[cpu].0.quiet.load(Ordering::Relaxed) == AWAY
    }

    pub(crate) fn go_in(&self, cpu: usize) {
        step();
        let ways = &self.seen[cpu].0.ways;
        ways.store((ways.load(Ordering::Relaxed) + 1) | 1, Ordering::Relaxed);
    }

    pub(crate) fn missed(&self, cpu: usize) -> Option<Moment> {
        step();
        let awaited = self.asked.0.awaited.load(Ordering::SeqCst);
        step();
        let awaited = awaited.max(self.owed[cpu].0.awaited.load(Ordering::SeqCst));
        (self.seen[cpu].0.quiet.load(Ordering::Relaxed) < awaited).then_some(Moment(awaited))
    }

    /// Whether the vCPU has been quiet since every moment that there is.
    #[cfg(feature = "checks")]
    pub(crate) fn is_quiet_since_all(&self, cpu: usize) -> bool {
        self.seen[cpu].0.quiet.load(Ordering::SeqCst) == self.now.0.load(Ordering::SeqCst)
    }

    pub(crate) fn come_out(&self, cpu: usize) {
        step();
        let ways = &self.seen[cpu].0.ways;
        ways.store((ways.load(Ordering::Relaxed) + 1) & !1, Ordering::Release);
    }

    /// How often vCPUs have gone in and out, all together. `None`: one is in translated code. Between two answers that are the same
    /// none was there: each goes only up.
    pub(crate) fn ways(&self) -> Option<u64> {
        let mut ways = (self.seen.iter()).map(|Line(seen)| seen.ways.load(Ordering::Relaxed));
        ways.try_fold(0, |all, its| (its & 1 == 0).then_some(all + its))
    }

    /// Marks were taken from vCPU `cpu` that gates read, before a moment that has come. Whoever has its lock says so, and gives
    /// it back after that: so whoever finds later that the vCPU has no mark sees when it lost it, however long ago that was, and
    /// whoever took it.
    pub(crate) fn lose(&self, cpu: usize, at: Moment) {
        step();
        self.owed[cpu].0.lost.fetch_max(at.0, Ordering::SeqCst);
    }

    /// Something could be used again if all had been quiet since `moment`, but nobody waits for it. The next `dsb` that has a moment
    /// to wait for [asks](Moments::with_wanted) them: a vCPU that stays in its code is quiet at no other time. The moment is one that
    /// has come: until it does, nobody can be quiet since then, and that `dsb` would wait for it.
    pub(crate) fn want(&self, moment: Moment) {
        // Not by `now`, whose step would give debug builds other orders.
        debug_assert!(
            moment.0 <= self.now.0.load(Ordering::SeqCst),
            "it has yet to come"
        );
        step();
        if self.asked.0.wanted.load(Ordering::Relaxed) < moment.0 {
            self.asked.0.wanted.fetch_max(moment.0, Ordering::SeqCst);
        }
    }

    /// What somebody wants, if no `dsb` has asked for it. After the first has, whoever was in translated code has its interrupt, and
    /// whoever goes in [finds out itself](Moments::missed).
    fn unasked(&self) -> Option<Moment> {
        step();
        let wanted = self.asked.0.wanted.load(Ordering::Relaxed);
        step();
        (self.asked.0.awaited.load(Ordering::Relaxed) < wanted).then_some(Moment(wanted))
    }

    /// The moment for a `dsb` to ask for: its own, or what somebody [wants](Moments::want), if it has one and that is later.
    pub(crate) fn with_wanted(&self, moment: Moment) -> Moment {
        if moment == Moment::PAST {
            return moment;
        }
        self.unasked().map_or(moment, |wanted| wanted.max(moment))
    }

    /// Whether a `dsb` has to ask somebody for what is wanted.
    pub(crate) fn asks_for_wanted(&self) -> bool {
        let wanted = self.unasked();
        wanted.is_some_and(|wanted| (0..self.seen.len()).any(|cpu| self.is_behind(cpu, wanted)))
    }

    /// Who is in translated code and has not been quiet since `moment`, or since it lost a mark: a bit for each. The other
    /// moment is one that has come, and once each of them is quiet since that, they have let go.
    pub(crate) fn behind(&self, moment: Moment) -> (u64, Moment) {
        if moment == Moment::PAST {
            return (0, moment);
        }
        step();
        if self.asked.0.awaited.load(Ordering::Relaxed) < moment.0 {
            self.asked.0.awaited.fetch_max(moment.0, Ordering::SeqCst);
        }
        for Line(owed) in &self.owed {
            step();
            let lost = owed.lost.load(Ordering::SeqCst);
            if owed.awaited.load(Ordering::Relaxed) < lost {
                owed.awaited.fetch_max(lost, Ordering::SeqCst);
            }
        }
        // Either a vCPU that goes in is seen here, or it sees the moments.
        fence(Ordering::SeqCst);
        let (mut behind, mut last) = (0, moment);
        for (cpu, Line(owed)) in self.owed.iter().enumerate() {
            step();
            let its = moment.max(Moment(owed.awaited.load(Ordering::SeqCst)));
            if self.is_behind(cpu, its) {
                behind |= 1 << cpu;
                last = last.max(its);
            }
        }
        (behind, last)
    }

    /// Whether every vCPU has been quiet since `moment`.
    pub(crate) fn passed(&self, moment: Moment) -> bool {
        moment == Moment::PAST || self.oldest() >= moment
    }

    pub(crate) fn is_behind(&self, cpu: usize, moment: Moment) -> bool {
        self.seen.get(cpu).is_some_and(|Line(seen)| {
            step();
            // In this order: whoever has come out may go in again, but not without a look at `moment`.
            seen.ways.load(Ordering::SeqCst) & 1 != 0
                && seen.quiet.load(Ordering::SeqCst) < moment.0
        })
    }

    /// The latest moment that every vCPU has seen.
    pub(crate) fn oldest(&self) -> Moment {
        step();
        fence(Ordering::SeqCst);
        let seen = self
            .seen
            .iter()
            .map(|seen| seen.0.quiet.load(Ordering::SeqCst))
            .min();
        Moment(seen.unwrap_or(AWAY))
    }
}

/// What a drop was for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Dropped {
    Frames(RangeInclusive<u64>),
    Mapping(RangeInclusive<u64>),
    Everything,
}

impl Dropped {
    /// Whether the drop is for what `key` was translated from, or for the larger mapping of so many address bits that it was found by.
    pub(crate) fn hits(&self, key: &Key, wide: Option<u8>) -> bool {
        match self {
            Dropped::Frames(frames) => frames.contains(&key.frame),
            Dropped::Mapping(va) => {
                let va = wide.map_or_else(|| va.clone(), |bits| crate::around(va, bits));
                key.va_page <= *va.end() && key.va_page | (crate::PAGE - 1) >= *va.start()
            }
            Dropped::Everything => true,
        }
    }
}

/// How many drops back a translation can be checked against. One that took longer starts again.
const KEPT: usize = 256;

/// The latest drops, each with its moment, the newest first.
pub(crate) struct Recent {
    /// A ring.
    drops: Box<[(Moment, Dropped)]>,
    newest: usize,
}

impl Recent {
    pub(crate) fn new() -> Recent {
        Recent {
            drops: (0..KEPT)
                .map(|_| (Moment::PAST, Dropped::Everything))
                .collect(),
            newest: 0,
        }
    }

    /// Notes a drop. `at` is later than every one before. If it is of the same as the last one, that one goes: who asks wants to know of any
    /// behind a moment. A kernel that brings in one page of code drops it 256 times.
    pub(crate) fn note(&mut self, at: Moment, dropped: Dropped) {
        if self.drops[self.newest].1 != dropped {
            self.newest = (self.newest + 1) % KEPT;
        }
        self.drops[self.newest] = (at, dropped);
    }

    /// Whether a drop after `since` was for `key`, or may have been, as it is not known any more.
    pub(crate) fn overtook(&self, key: &Key, since: Moment) -> bool {
        let (newer, older) = self.drops.split_at(self.newest + 1);
        for (at, dropped) in newer.iter().rev().chain(older.iter().rev()) {
            if *at <= since {
                return false;
            }
            // The only mappings here are those of a cache without marks, where nobody says by which one he has found a page.
            if dropped.hits(key, None) {
                return true;
            }
        }
        regret::thrown(Bound::Overtaken, regret::hash(&[key.frame, key.va_page]));
        true
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::tests::{Come, delay};

    /// On two real CPUs, as it is their store buffers that this is about. One writes and asks for the coming moment, and the other
    /// makes that and is quiet. Without the fence in `coming`, x86 lets the look at the moment go before the write.
    #[test]
    fn who_is_quiet_since_a_coming_moment_has_seen_what_was_written_before_it() {
        let moments = Moments::new(1);
        // A list, and what leads to the last one. The other CPU has the lines, so that the writes take long.
        let list = [const { Line(AtomicU64::new(0)) }; 16];
        let last = Line([const { AtomicU64::new(0) }; 2]);
        let come = Come::default();
        let (coming, is_last) = (AtomicU64::new(0), AtomicBool::new(false));
        let (mut rounds, mut missed) = (0, 0);
        let end = Instant::now() + Duration::from_secs(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for round in 1.. {
                    come.meet(0);
                    // It has the moment at hand.
                    core::hint::black_box(moments.now());
                    come.meet(0);
                    delay(round);
                    for Line(entry) in &list {
                        entry.store(round, Ordering::Relaxed);
                    }
                    last.0[0].store(round, Ordering::Release);
                    let moment = moments.coming();
                    coming.store(moment.0, Ordering::Relaxed);
                    come.meet(0);
                    if is_last.load(Ordering::Relaxed) {
                        break;
                    }
                }
            });
            for round in 1.. {
                for Line(entry) in &list {
                    entry.store(0, Ordering::Relaxed);
                }
                last.0[1].store(round, Ordering::SeqCst);
                come.meet(1);
                is_last.store(Instant::now() > end, Ordering::Relaxed);
                come.meet(1);
                delay(round / 16);
                moments.next();
                moments.quiet(0);
                let found = last.0[0].load(Ordering::Acquire);
                come.meet(1);
                let has_passed = moments.passed(Moment(coming.load(Ordering::Relaxed)));
                missed += u64::from(has_passed && found != round);
                rounds = round;
                if is_last.load(Ordering::Relaxed) {
                    break;
                }
            }
        });
        assert_eq!(
            missed, 0,
            "of {rounds} times it was quiet and had not seen the write"
        );
    }
}
