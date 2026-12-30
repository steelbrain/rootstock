//! Kicks, by which macOS's kernel gives a lock on: who waits for one sleeps until whoever had it kicks him.
//!
//! On a host whose CPUs are all taken a vCPU that is woken waits for one, for half a millisecond to some. The lock stands still meanwhile, more come
//! than go, and the queue never ends: six vCPUs on Windows stood in it for minutes. KVM tells which vCPUs have no CPU, and runs one on request
//! ([`patience`](crate::patience)). Where the host does neither, the vCPUs [measure](Late) how long it is from a kick to who was kicked. While that is long, who
//! waits [watches](crate::rest) for about as long before he sleeps, so that a lock goes round among vCPUs that run.
use core::sync::atomic::{
    AtomicU8, AtomicU64,
    Ordering::{Relaxed, SeqCst},
};

use crate::lock::step;

const NOTHING: u8 = 0;
const KICKED: u8 = 1;
const WAITS: u8 = 2;

/// Whether a vCPU has been kicked, or waits until it is.
pub(crate) struct Kick {
    state: AtomicU8,
    /// When it was, by the time-stamp counter.
    at: AtomicU64,
}

impl Kick {
    pub(crate) const fn new() -> Kick {
        Kick {
            state: AtomicU8::new(NOTHING),
            at: AtomicU64::new(0),
        }
    }

    /// Whether it has a kick that it hasn't had.
    pub(crate) fn is_there(&self) -> bool {
        step();
        self.state.load(SeqCst) == KICKED
    }

    /// For a vCPU that hasn't begun.
    pub(crate) fn set(&self, is_there: bool) {
        self.state
            .store(if is_there { KICKED } else { NOTHING }, SeqCst);
    }

    /// Kicks it at `now`. Whether it waits, and so has to be called.
    #[must_use]
    pub(crate) fn kick(&self, now: u64) -> bool {
        self.at.store(now, Relaxed);
        step();
        self.state.swap(KICKED, SeqCst) == WAITS
    }

    /// The vCPU begins to wait. `false`: it has been kicked already.
    pub(crate) fn begins(&self) -> bool {
        step();
        self.state
            .compare_exchange(NOTHING, WAITS, SeqCst, SeqCst)
            .is_ok()
    }

    /// The wait is over, and the kernel is to look at its lock. When the kick was, if one has come: it has had that now.
    pub(crate) fn ends(&self) -> Option<u64> {
        step();
        let was = self.state.swap(NOTHING, SeqCst);
        (was == KICKED).then(|| self.at.load(Relaxed))
    }
}

/// How late kicks are, for all vCPUs. A `second` is that of the time-stamp counter.
pub(crate) struct Late {
    /// For how long to watch before a sleep. 0: kicks aren't late.
    length: AtomicU64,
    /// When one of them is to sleep at once, which tells how late they are now.
    next: AtomicU64,
}

impl Late {
    pub(crate) const fn new() -> Late {
        Late {
            length: AtomicU64::new(0),
            next: AtomicU64::new(0),
        }
    }

    /// Less than this is what the way out of a sleep takes.
    const fn least(second: u64) -> u64 {
        second / 5_000
    }

    /// For how long a vCPU that begins to wait watches for its kick before it sleeps.
    pub(crate) fn watch(&self, now: u64, second: u64) -> u64 {
        let length = self.length.load(Relaxed);
        if length == 0 {
            return 0;
        }
        let next = self.next.load(Relaxed);
        let then = now + second / 10;
        let is_the_one =
            now >= next && (self.next.compare_exchange(next, then, Relaxed, Relaxed)).is_ok();
        if is_the_one { 0 } else { length }
    }

    /// A vCPU has slept, and goes on so long after its kick.
    pub(crate) fn woke(&self, late: u64, now: u64, second: u64) {
        if late < Self::least(second) {
            return self.is_shorter(second);
        }
        // To watch for as long as a sleep costs is at most twice what the better of the two would have been.
        self.length.store((2 * late).min(second / 100), Relaxed);
        self.next.store(now + second / 10, Relaxed);
    }

    /// Kicks are less late than that, or it was of no use to watch, as where there are more vCPUs than CPUs.
    pub(crate) fn is_shorter(&self, second: u64) {
        let half = self.length.load(Relaxed) / 2;
        let half = if half < Self::least(second) { 0 } else { half };
        self.length.store(half, Relaxed);
    }
}

/// How long it was from kicks to who was kicked, since the last telling: of those who watched, and of those who slept.
pub(crate) struct Sum {
    times: AtomicU64,
    all: AtomicU64,
    most: AtomicU64,
}

impl Sum {
    pub(crate) const fn new() -> Sum {
        Sum {
            times: AtomicU64::new(0),
            all: AtomicU64::new(0),
            most: AtomicU64::new(0),
        }
    }

    pub(crate) fn note(&self, took: u64) {
        self.times.fetch_add(1, Relaxed);
        self.all.fetch_add(took, Relaxed);
        self.most.fetch_max(took, Relaxed);
    }

    /// How many, how long on average and at most. It begins anew.
    pub(crate) fn take(&self) -> [u64; 3] {
        let [times, all, most] =
            [&self.times, &self.all, &self.most].map(|sum| sum.swap(0, Relaxed));
        [times, all.checked_div(times).unwrap_or(0), most]
    }
}

#[cfg(test)]
mod tests {
    use super::Late;

    const SECOND: u64 = 3_000_000_000;
    const MS: u64 = SECOND / 1000;

    #[test]
    fn nobody_watches_where_kicks_are_not_late() {
        let late = Late::new();
        for n in 1..100 {
            assert_eq!(late.watch(n * MS, SECOND), 0);
            late.woke(MS / 20, n * MS, SECOND);
        }
    }

    #[test]
    fn one_late_kick_has_all_watch_but_one_every_tenth_of_a_second() {
        let late = Late::new();
        late.woke(3 * MS, 10 * MS, SECOND);
        assert_eq!(late.watch(11 * MS, SECOND), 6 * MS);
        let sleeps = (11..511).filter(|n| late.watch(n * MS, SECOND) == 0);
        assert_eq!(sleeps.count(), 5);
        late.woke(400 * MS, 600 * MS, SECOND);
        assert_eq!(late.watch(601 * MS, SECOND), 10 * MS, "never longer");
    }

    #[test]
    fn it_ends_once_kicks_come_soon_or_watching_is_of_no_use() {
        for ends in [
            |late: &Late| late.woke(MS / 50, 0, SECOND),
            |late: &Late| {
                late.is_shorter(SECOND);
            },
        ] {
            let late = Late::new();
            late.woke(3 * MS, 10 * MS, SECOND);
            for _ in 0..5 {
                assert_ne!(late.length.load(super::Relaxed), 0);
                ends(&late);
            }
            assert_eq!(late.length.load(super::Relaxed), 0);
        }
    }
}
