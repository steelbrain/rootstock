//! What each vCPU did when: with the feature `counts`, for whoever asks why something took long though no vCPU worked for so
//! long. The sums of `counts` can't say who waited for whom.
//!
//! Each vCPU has a ring of [`Record`]s in one block of the monitor's memory, which the host reads: the log says where it is. A
//! record is a stretch of time in one state, which lasts until the next one's begin, or an instant. A state is a number of
//! `counts`: the kind of thing in the high half, more about it in the low one.
//!
//! A busy vCPU leaves translated code up to a million times a second, mostly for less than a microsecond. So a stretch goes on
//! over visits to other states until the vCPU has been away for [`SHORTEST`], and says how much of it they were.
//!
//! The block, all numbers little-endian. 8 bytes each: [`MAGIC`], the number of the guest's vCPUs, ticks of the time-stamp counter in a second,
//! records in a ring, the counter at the start, [`SHORTEST`] in ticks. From 64 on, 64 bytes for each vCPU, 8 bytes each: how many records it has
//! written; the state that it is in now, and since when; the state and begin of the stretch that isn't written yet. From
//! [`HEADER`] on the rings, one behind the other, and behind the guest's that of the monitor's own vCPU, if there is one. Record `n` of a vCPU is at `n` modulo the length of its ring.
//!
//! One instruction of a program leaves an instant of its own: `hlt` with 0x7a11, 0x7a12, 0x7a13 or 0x7a14. The third does nothing else.

/// An instant, no stretch.
const INSTANT: u32 = 1 << 31;
/// [`Record::cause`] of a rest that a timer ended, or something that is no vCPU.
pub(crate) const TIMER: u64 = 0xfe;
pub(crate) const OTHER: u64 = 0xff;

/// The kind of translated code, among the states.
pub(crate) const CODE: u32 = 1;
/// Those of rest: asleep, and watching for work.
pub(crate) const RESTS: [u32; 2] = [21, 35];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct Record {
    begin: u64,
    state: u32,
    /// Ticks of it in visits to the monitor, and to code of the other level.
    monitor: u32,
    code: u32,
    /// The ns of it in which the vCPU had something to do and the host gave it no CPU.
    stolen: u32,
    /// Of a wait: whom for, a bit for each vCPU; of one for a lock, its holder's number and 1. Of a rest: what ended it, the number
    /// of the vCPU that called, below the time at which it did, or [`TIMER`] or [`OTHER`]; 0 if the vCPU only stopped to watch. Of a call: whom, a bit for each.
    cause: u64,
}

impl Record {
    pub(crate) const fn instant(begin: u64, state: u32, cause: u64) -> Record {
        Record {
            begin,
            state: state | INSTANT,
            monitor: 0,
            code: 0,
            stolen: 0,
            cause,
        }
    }
}

/// One visit to a state, by when it began.
#[derive(Clone, Copy, Debug)]
struct Visit {
    state: u32,
    since: u64,
    cause: u64,
}

/// What a vCPU was at since its last record.
#[derive(Debug)]
pub(crate) struct Line {
    now: Visit,
    /// The stretch, by its first visit, with the last one's cause.
    stretch: Visit,
    /// When the vCPU was in its state last, and what it had been without a CPU by then and by the stretch's begin.
    last: u64,
    stolen: [u64; 2],
    /// Ticks in visits to the monitor and to code: within the stretch, and since `last`.
    within: [u64; 2],
    away: [u64; 2],
    /// The longest visit since `last`, and its length.
    longest: (Visit, u64),
}

const fn kind(state: u32) -> u32 {
    state >> 16
}

fn is_code(state: u32) -> usize {
    (kind(state) == CODE).into()
}

impl Line {
    pub(crate) const NEW: Line = {
        let none = Visit {
            state: 0,
            since: 0,
            cause: 0,
        };
        Line {
            now: none,
            stretch: none,
            last: 0,
            stolen: [0; 2],
            within: [0; 2],
            away: [0; 2],
            longest: (none, 0),
        }
    };

    /// The state that it is in is this one, and was since it began.
    pub(crate) fn rename(&mut self, state: u32) {
        self.now.state = state;
    }

    /// What the vCPU is at now.
    pub(crate) const fn state(&self) -> u32 {
        self.now.state
    }

    /// What the visit that is about to end was for.
    pub(crate) fn because(&mut self, cause: u64) {
        self.now.cause = cause;
    }

    /// The state and the begin of the stretch.
    pub(crate) const fn stretch(&self) -> (u32, u64) {
        (self.stretch.state, self.stretch.since)
    }

    /// The vCPU goes to another state at `now`. The host had no CPU for it for `stolen` ns so far. Gives a stretch that is over, if
    /// it has been away from that for `shortest`.
    pub(crate) fn change(
        &mut self,
        now: u64,
        stolen: u64,
        shortest: u64,
        state: u32,
    ) -> Option<Record> {
        let visit = self.now;
        self.now = Visit {
            state,
            since: now,
            cause: 0,
        };
        if visit.since == 0 {
            (self.stretch, self.last, self.stolen) = (self.now, now, [stolen; 2]);
            return None;
        }
        let length = now - visit.since;
        if visit.state == self.stretch.state {
            // Each rest that something ended is one of its own.
            let is_rest = RESTS.contains(&kind(visit.state));
            let is_another = is_rest && self.stretch.cause != 0;
            self.within = [0, 1].map(|of| self.within[of] + self.away[of]);
            let over = is_another.then(|| self.over());
            if is_another {
                (self.stretch, self.within) = (visit, [0; 2]);
                self.stolen[0] = self.stolen[1];
            }
            if visit.cause != 0 {
                self.stretch.cause = visit.cause;
            }
            self.stay(now, stolen);
            return over;
        }
        self.away[is_code(visit.state)] += length;
        if length >= self.longest.1 {
            self.longest = (visit, length);
        }
        if now - self.last < shortest {
            return None;
        }
        let over = self.over();
        let (longest, length) = self.longest;
        self.away[is_code(longest.state)] -= length;
        self.within = self.away;
        self.stretch = Visit {
            since: self.last,
            ..longest
        };
        self.stolen[0] = self.stolen[1];
        self.stay(now, stolen);
        Some(over)
    }

    fn stay(&mut self, now: u64, stolen: u64) {
        (self.last, self.stolen[1]) = (now, stolen);
        (self.away, self.longest.1) = ([0; 2], 0);
    }

    fn over(&self) -> Record {
        let short = |long: u64| u32::try_from(long).unwrap_or(u32::MAX);
        let [monitor, code] = self.within.map(short);
        Record {
            begin: self.stretch.since,
            state: self.stretch.state,
            monitor,
            code,
            stolen: short(self.stolen[1] - self.stolen[0]),
            cause: self.stretch.cause,
        }
    }
}

#[cfg(target_os = "none")]
pub(crate) use block::*;

#[cfg(target_os = "none")]
mod block {
    use core::sync::atomic::{
        AtomicU64,
        Ordering::{Relaxed, Release},
    };

    use super::{Line, Record};
    use crate::percpu::me;
    use crate::x86::rdtsc;
    use crate::{heap, log, start};

    /// `RTSTIML1`, as a number that is read from memory.
    const MAGIC: u64 = u64::from_le_bytes(*b"RTSTIML1");
    const HEADER: u64 = 8192;
    /// The most memory that is given in one piece, by the frames in it as a power of two.
    const MOST: usize = 14;
    /// Where the block is, by the guest's physical address, or 0 before there is one, and the records in a ring.
    static AT: AtomicU64 = AtomicU64::new(0);
    static LENGTH: AtomicU64 = AtomicU64::new(0);
    /// How long the block is.
    static END: AtomicU64 = AtomicU64::new(0);
    static SHORTEST: AtomicU64 = AtomicU64::new(0);
    /// By which vCPU each was called and when, as [`Record::cause`] has it, or 0.
    static CALLED: [AtomicU64; abi::MAX_CPUS as usize] =
        [const { AtomicU64::new(0) }; abi::MAX_CPUS as usize];
    /// The last of them that each vCPU has attended to, for the interrupt that it takes then.
    static HEARD: [AtomicU64; abi::MAX_CPUS as usize] =
        [const { AtomicU64::new(0) }; abi::MAX_CPUS as usize];

    /// Before the vCPUs run.
    pub(crate) fn init() {
        let boot = start::boot();
        let frames = boot.heap.len / 8 / crate::frames::FRAME;
        let order = MOST.min(frames.max(1).ilog2() as usize);
        let Some(at) = heap::zeroed(order) else {
            log::log!("counts: no room for a timeline");
            return;
        };
        let len = crate::frames::FRAME << order;
        let rings = u64::from(boot.cpus + boot.own_cpus);
        let length = (len - HEADER) / (rings * size_of::<Record>() as u64);
        let shortest = boot.tsc_hz / 500_000;
        let words = [
            MAGIC,
            boot.cpus.into(),
            boot.tsc_hz,
            length,
            rdtsc(),
            shortest,
        ];
        for (n, word) in (0..).zip(words) {
            word_at(at + n * 8).store(word, Relaxed);
        }
        SHORTEST.store(shortest, Relaxed);
        LENGTH.store(length, Relaxed);
        END.store(len, Relaxed);
        AT.store(at, Release);
        log::log!("counts: timeline at {at:#x}, {len} bytes");
    }

    /// A word of the block.
    fn word_at(at: u64) -> &'static AtomicU64 {
        // SAFETY: only words of the block are asked for, which is aligned, is never given back, and is only used as such.
        unsafe { &*heap::reach(at).cast::<AtomicU64>() }
    }

    fn own(at: u64, word: u64) -> &'static AtomicU64 {
        word_at(at + 64 * (1 + u64::from(me().number)) + 8 * word)
    }

    fn write(at: u64, record: Record) {
        let (count, length) = (own(at, 0), LENGTH.load(Relaxed));
        let number = count.load(Relaxed);
        let place = u64::from(me().number) * length + number % length;
        let from = HEADER + place * size_of::<Record>() as u64;
        // What lies behind the block is somebody else's.
        assert!(
            from + size_of::<Record>() as u64 <= END.load(Relaxed),
            "a vCPU without a ring"
        );
        let to = heap::reach(at + from).cast::<Record>();
        // SAFETY: inside this vCPU's ring, which nobody else writes. The host may read a record half-written if it reads while
        // this runs, and leaves out those that aren't counted.
        unsafe { to.write_volatile(record) };
        count.store(number + 1, Release);
    }

    /// This vCPU, whose line that is, goes to another state. Without `is_told` nobody is to know.
    pub(crate) fn change(line: &mut Line, now: u64, state: u32, is_told: bool) {
        let at = AT.load(Relaxed);
        if at == 0 {
            return;
        }
        let stolen = crate::patience::stolen();
        if let Some(over) = line.change(now, stolen, SHORTEST.load(Relaxed), state)
            && is_told
        {
            write(at, over);
            let (state, since) = line.stretch();
            own(at, 3).store(state.into(), Relaxed);
            own(at, 4).store(since, Relaxed);
        }
        if !is_told {
            return;
        }
        own(at, 1).store(state.into(), Relaxed);
        own(at, 2).store(now, Relaxed);
    }

    pub(crate) fn instant(state: u32, cause: u64) {
        let at = AT.load(Relaxed);
        if at != 0 {
            write(at, Record::instant(rdtsc(), state, cause));
        }
    }

    /// This vCPU has something for `cpus`, a bit each by number.
    pub(crate) fn calls(cpus: u64) {
        let cause = rdtsc() << 8 | u64::from(me().number);
        for (cpu, called) in CALLED.iter().enumerate() {
            if cpus >> cpu & 1 != 0 {
                // The first one is who it wakes up for.
                let _ = called.compare_exchange(0, cause, Relaxed, Relaxed);
            }
        }
    }

    /// Who has called this vCPU, or 0. It attends to that.
    pub(crate) fn heard() -> u64 {
        let me = me().number as usize;
        let called = CALLED[me].swap(0, Relaxed);
        if called != 0 {
            HEARD[me].store(called, Relaxed);
        }
        called
    }

    /// Who has called it last, or 0 if that was asked before.
    pub(crate) fn last_heard() -> u64 {
        HEARD[me().number as usize].swap(0, Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EL0: u32 = CODE << 16;
    const EL1: u32 = CODE << 16 | 1;
    const LINK: u32 = 3 << 16;
    const WAIT: u32 = 31 << 16;
    const ASLEEP: u32 = RESTS[0] << 16;
    const SHORTEST: u64 = 100;

    /// What a vCPU leaves that was so long in each state, with that cause.
    fn records(visits: &[(u32, u64, u64)]) -> Vec<Record> {
        let (mut line, mut now, mut all) = (Line::NEW, 1000, Vec::new());
        // What it does last is not over.
        let states = visits.iter().map(|visit| visit.0).chain([0]);
        for (n, state) in states.enumerate() {
            if let Some(&(_, length, cause)) = n.checked_sub(1).map(|n| &visits[n]) {
                now += length;
                line.because(cause);
            }
            all.extend(line.change(now, now / 10, SHORTEST, state));
        }
        all
    }

    fn stretch(begin: u64, state: u32, [monitor, code]: [u32; 2], cause: u64) -> Record {
        Record {
            begin,
            state,
            monitor,
            code,
            stolen: 0,
            cause,
        }
    }

    /// Without what the host took, which is another test's.
    fn told(visits: &[(u32, u64, u64)]) -> Vec<Record> {
        let bare = |record| Record {
            stolen: 0,
            ..record
        };
        records(visits).into_iter().map(bare).collect()
    }

    #[test]
    fn short_visits_are_part_of_the_stretch_around_them() {
        let visits = [
            (EL0, 500, 0),
            (LINK, 30, 0),
            (EL0, 10, 0),
            (LINK, 40, 0),
            (EL1, 20, 0),
            (EL0, 500, 0),
            (WAIT, 200, 5),
            (EL0, 300, 0),
        ];
        assert_eq!(
            told(&visits),
            [
                stretch(1000, EL0, [70, 20], 0),
                stretch(2100, WAIT, [0; 2], 5),
            ]
        );
    }

    #[test]
    fn many_short_visits_to_other_states_are_a_stretch_of_the_longest() {
        let visits = [
            (WAIT, 500, 1),
            (EL1, 40, 0),
            (LINK, 20, 0),
            (EL1, 50, 0),
            (EL1, 400, 0),
            (WAIT, 100, 2),
        ];
        assert_eq!(
            told(&visits),
            [
                stretch(1000, WAIT, [0; 2], 1),
                stretch(1500, EL1, [20, 40], 0),
            ]
        );
    }

    #[test]
    fn a_rest_right_behind_another_is_one_of_its_own() {
        let visits = [
            (ASLEEP, 500, 7),
            (LINK, 30, 0),
            (ASLEEP, 5, 8),
            (LINK, 20, 0),
            (EL1, 200, 0),
        ];
        assert_eq!(
            told(&visits),
            [
                stretch(1000, ASLEEP, [30, 0], 7),
                stretch(1530, ASLEEP, [0; 2], 8),
            ]
        );
    }

    #[test]
    fn what_the_host_took_is_the_stretchs_that_it_was_in() {
        let mut line = Line::NEW;
        assert_eq!(line.change(1000, 0, SHORTEST, EL0), None);
        assert_eq!(line.change(2000, 70, SHORTEST, LINK), None);
        let of = |record: Option<Record>| record.map(|record| (record.state, record.stolen));
        assert_eq!(of(line.change(9000, 7070, SHORTEST, EL0)), Some((EL0, 70)));
        assert_eq!(
            of(line.change(9500, 7070, SHORTEST, LINK)),
            Some((LINK, 7000))
        );
    }

    #[test]
    fn stretches_follow_each_other_without_a_gap() {
        let mut seed = 1_u64;
        let mut random = |most: u64| {
            seed = seed.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (seed >> 33) % most
        };
        let visits: Vec<_> = (0..10_000)
            .map(|_| {
                let state = [EL0, EL1, LINK, WAIT, ASLEEP][random(5) as usize];
                (state, 1 + random(90) * random(4), 0)
            })
            .collect();
        let records = told(&visits);
        assert!(records.len() > 1000);
        for pair in records.windows(2) {
            let length = pair[1].begin - pair[0].begin;
            let visited = u64::from(pair[0].monitor) + u64::from(pair[0].code);
            assert!(length > visited, "{pair:?}");
        }
    }
}
