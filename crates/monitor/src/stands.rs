//! What waits for the monitor's own locks cost those vCPUs that have something to do, for the log of every minute: how long they waited in all, the
//! longest wait with the place that waited, and the longest stretch in which no vCPU ran ARM code though one had some to run. macOS stands as a whole
//! in one of those, and it may be made of many waits, each too short to be seen by itself. Whoever has a record of late pictures beside this
//! log finds them by the time of day, which stands beside each.
//!
//! **Nobody does anything for this who doesn't wait.** With the feature `counts` the lock's word [names](regret::locks::Held) the place that took it, which is
//! told in place of the one that waited. Whoever waits [looks](look), at some of its turns, whether any vCPU is in ARM code. They [count](cache::Cache::ways_in_and_out) their ways in and out, so two looks that find the same count
//! know that nobody was there in between, however far apart they are. So a stretch is told if somebody waited in it, and as long as it was from the first look
//! to the last: up to [`APART`] less at each end. One without a wait isn't seen, as when a single vCPU is at a device and all others sleep.
//!
//! A vCPU that sleeps for want of work has none to run, and what it waits for in work that can wait keeps nobody.
use core::fmt::{Display, Formatter};

#[cfg(target_os = "none")]
pub(crate) use on::*;

/// Looks are so far apart, as a part of a second: each takes the lines of all vCPUs' counts away from them.
const APART: u64 = 10_000;

/// A stretch without ARM code, as far as somebody has seen it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stretch {
    /// When it began, or 0: there is none.
    since: u64,
    /// The count of all ways in and out.
    ways: u64,
    /// The last look, whose it was, and for how long that vCPU had ever slept.
    last: u64,
    by: u64,
    slept: u64,
}

/// Who looks: his number, since when he is awake, by the count of what he has slept.
#[derive(Clone, Copy, Debug)]
struct Waiter {
    cpu: u64,
    since: u64,
    slept: u64,
}

impl Stretch {
    /// What it is as `who` looks at `now`. `ways`: `None` if somebody runs ARM code. `is_awake`: whether that vCPU has something to do still, and has
    /// had all the time since it had slept for so long.
    fn goes_on(
        self,
        now: u64,
        ways: Option<u64>,
        who: Waiter,
        is_awake: impl Fn(u64, u64) -> bool,
    ) -> Stretch {
        let Some(ways) = ways else {
            return Stretch::default();
        };
        // The host may have let `who` stand between reading the clock and this, and others have looked meanwhile.
        let now = now.max(self.last);
        let since = if self.since == 0 || self.ways != ways {
            now
        } else if who.since <= self.last || is_awake(self.by, self.slept) {
            self.since
        } else {
            // Nobody ran since then, but nobody may have had anything to run before this one.
            who.since
        };
        Stretch {
            since,
            ways,
            last: now,
            by: who.cpu,
            slept: who.slept,
        }
    }
}

/// Nanoseconds since 1970, as a date and time of day.
#[derive(Clone, Copy, Debug)]
struct Utc(u64);

impl Display for Utc {
    fn fmt(&self, to: &mut Formatter<'_>) -> core::fmt::Result {
        let ms = self.0 / 1_000_000;
        let (mut days, of_day) = (ms / 86_400_000, ms % 86_400_000);
        let is_leap = |year: u64| {
            year.is_multiple_of(4) && !year.is_multiple_of(100) || year.is_multiple_of(400)
        };
        let mut year = 1970;
        while days >= 365 + u64::from(is_leap(year)) {
            days -= 365 + u64::from(is_leap(year));
            year += 1;
        }
        let february = 28 + u64::from(is_leap(year));
        let mut month = 1;
        for its in [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30] {
            if days < its {
                break;
            }
            days -= its;
            month += 1;
        }
        let [hours, minutes, seconds] =
            [(3_600_000, 24), (60_000, 60), (1000, 60)].map(|(part, most)| of_day / part % most);
        write!(
            to,
            "{year}-{month:02}-{:02}T{hours:02}:{minutes:02}:{seconds:02}.{:03}Z",
            days + 1,
            ms % 1000
        )
    }
}

#[cfg(target_os = "none")]
mod on {
    use core::fmt::{Display, Formatter};
    use core::sync::atomic::{
        AtomicBool, AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    };

    use cache::{Cache, RoomLeft, Took};
    use regret::locks::{Holders, Longest, Place, Waited};

    use super::{APART, Stretch, Utc, Waiter};
    use crate::kicks::Sum;
    use crate::percpu::me;
    use crate::{alone, hearing, host, log, own, patience, start, x86};

    /// Cycles that they waited since the last telling, all together; the longest wait, and the longest stretch.
    static ALL: AtomicU64 = AtomicU64::new(0);
    static WAIT: Longest = Longest::new();
    static FOR: Holders = Holders::new();
    static STOOD: Longest = Longest::new();

    /// When to look again; whether somebody does; and the [`Stretch`], word by word, which is his meanwhile.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static IS_LOOKING: AtomicBool = AtomicBool::new(false);
    static STRETCH: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

    /// Each vCPU's own: since when it is awake at the least, and for how long it had slept by then.
    #[repr(align(64))]
    struct Awake([AtomicU64; 2]);
    static AWAKE: [Awake; abi::MAX_CPUS as usize] =
        [const { Awake([const { AtomicU64::new(0) }; 2]) }; abi::MAX_CPUS as usize];

    /// Whether this vCPU keeps the ARM system waiting as it waits.
    fn has_work() -> bool {
        !own::is_it() && !patience::is_asleep(me().number as usize)
    }

    /// A wait for a lock is over.
    #[cold]
    pub(crate) fn waited(wait: &Waited) {
        if patience::name() == regret::locks::ANYBODY || !has_work() {
            return;
        }
        let cycles = wait.until.saturating_sub(wait.since);
        ALL.fetch_add(cycles, Relaxed);
        WAIT.note(cycles, wait.holder, wait.until);
        FOR.note(wait.holder, cycles);
    }

    /// Whether any vCPU is in ARM code now, and for how long none has been. For one that waits, at some of its turns.
    pub(crate) fn look() {
        if !has_work() {
            return;
        }
        let (cpu, now) = (me().number as usize, x86::rdtsc());
        let (Awake([since, before]), slept) = (&AWAKE[cpu], hearing::slept(cpu));
        if since.load(Relaxed) == 0 || before.load(Relaxed) != slept {
            since.store(now, Relaxed);
            before.store(slept, Relaxed);
        }
        let next = NEXT.load(Relaxed);
        let then = now + start::boot().tsc_hz / APART;
        if now < next
            || NEXT.compare_exchange(next, then, Relaxed, Relaxed).is_err()
            || IS_LOOKING.swap(true, Acquire)
        {
            return;
        }
        let who = Waiter {
            cpu: cpu as u64,
            since: since.load(Relaxed),
            slept,
        };
        let is_awake = |cpu: u64, slept: u64| {
            !patience::is_asleep(cpu as usize) && hearing::slept(cpu as usize) == slept
        };
        let [since, ways, last, by, before] = STRETCH.each_ref().map(|word| word.load(Relaxed));
        let stretch = Stretch {
            since,
            ways,
            last,
            by,
            slept: before,
        };
        // Before there is a cache nobody runs ARM code.
        let ways = host::cache_if_there().map_or(Some(0), Cache::ways_in_and_out);
        // Not `now`, which may be from long before the look was this vCPU's: a stretch would begin then, though somebody ran since.
        let stretch = stretch.goes_on(x86::rdtsc(), ways, who, is_awake);
        let Stretch {
            since,
            ways,
            last,
            by,
            slept,
        } = stretch;
        for (word, value) in STRETCH.iter().zip([since, ways, last, by, slept]) {
            word.store(value, Relaxed);
        }
        if since != 0 {
            STOOD.note(last - since, Place::NOWHERE, last);
        }
        IS_LOOKING.store(false, Release);
    }

    /// The time of day at some value of the time-stamp counter, or how long that was after the start if the host doesn't say what time it is.
    struct When {
        at: u64,
        /// The time of day in ns and the counter's value, read together.
        now: Option<(u64, u64)>,
    }

    impl Display for When {
        fn fmt(&self, to: &mut Formatter<'_>) -> core::fmt::Result {
            let Some((ns, now)) = self.now else {
                return write!(to, "{} ms after the start", hearing::after_start(self.at));
            };
            let ago = u128::from(now.saturating_sub(self.at)) * 1_000_000_000;
            let ago = ago / u128::from(start::boot().tsc_hz.max(1));
            write!(to, "{}", Utc(ns.saturating_sub(ago as u64)))
        }
    }

    struct Where(Place);

    impl Display for Where {
        fn fmt(&self, to: &mut Formatter<'_>) -> core::fmt::Result {
            match self.0.location() {
                Some(at) => write!(to, "{}:{}", at.file(), at.line()),
                None => to.write_str("nobody"),
            }
        }
    }

    /// What was waited for the most since the last telling.
    struct Most;

    impl Display for Most {
        fn fmt(&self, to: &mut Formatter<'_>) -> core::fmt::Result {
            for (n, sum) in FOR.take::<5>().enumerate() {
                let between = if n == 0 { "; the most at " } else { ", " };
                let (at, ms) = (Where(sum.holder), hearing::milliseconds(sum.cycles));
                write!(to, "{between}{at} {ms} ms in {}", sum.times)?;
            }
            Ok(())
        }
    }

    /// Says it in one line, and begins anew.
    pub(crate) fn tell() {
        let all = ALL.swap(0, Relaxed);
        let ((wait, holder, over), (stood, _, until)) = (WAIT.take(), STOOD.take());
        let us = |cycles: u64| cycles / (start::boot().tsc_hz / 1_000_000).max(1);
        let now = x86::time_of_day();
        log::log!(
            "monitor: from the last of these lines until {} ms after the start: vCPUs with something to do waited for the monitor's own locks for {} ms in all, {} us at the longest, at {}, until {}; the longest that none ran ARM code though one waited to was {} us, until {}{Most}",
            hearing::since_start(),
            hearing::milliseconds(all),
            us(wait),
            Where(holder),
            When { at: over, now },
            us(stood),
            When { at: until, now }
        );
        if let Some(cache) = host::cache_if_there() {
            tell_of_room(cache, us, now);
        }
        let [watched, slept] = host::HANDED.each_ref().map(Sum::take);
        if watched[0] + slept[0] != 0 {
            log::log!(
                "monitor: in the same time: a lock of the ARM system's was given on to {} vCPUs that watched for it, {} us from the kick on average and {} at the longest; and to {} that slept, {} us and {}",
                watched[0],
                us(watched[1]),
                us(watched[2]),
                slept[0],
                us(slept[1]),
                us(slept[2])
            );
        }
        // Programs hardly have what this is for. One that had it at every turn made a whole machine five times as slow, and no line said so.
        let [times, kept, longest] = alone::taken();
        if times != 0 {
            log::log!(
                "monitor: in the same time: a vCPU was alone for a pair of exclusives {times} times, which kept all others out for {} us, {} at the longest",
                us(kept),
                us(longest)
            );
        }
    }

    /// The same of the store for translated code. If it is full a vCPU has to make room before it can go on.
    fn tell_of_room(cache: &Cache, us: impl Fn(u64) -> u64, now: Option<(u64, u64)>) {
        static GONE: AtomicU64 = AtomicU64::new(0);
        static BACK: AtomicU64 = AtomicU64::new(0);
        static FORGOTTEN: AtomicU64 = AtomicU64::new(0);
        let room = cache.room();
        host::note_ends(&room);
        let RoomLeft {
            code: [programs, kernel],
            notes,
            gone,
            back,
            forgotten,
            soon,
        } = room;
        let gone = gone[0] + gone[1];
        let went = gone - GONE.swap(gone, Relaxed);
        let back = back - BACK.swap(back, Relaxed);
        let forgotten = forgotten - FORGOTTEN.swap(forgotten, Relaxed);
        let [(code, at), (room, until)] = [Took::Code, Took::Room].map(|what| cache.longest(what));
        log::log!(
            "monitor: in the same time: {went} units went to make room; the room for programs' code is {programs} % full, that for the kernel's {kernel} % and that for notes {notes} %; {back} units came back that had gone so, and {forgotten} are forgotten, so nobody will see it if they do; the longest that a vCPU heard nothing as it got new code was {} us, until {}, and as it made room for some {} us, until {}",
            us(code),
            When { at, now },
            us(room),
            When { at: until, now }
        );
        static SOON: [[AtomicU64; 2]; 3] = [const { [const { AtomicU64::new(0) }; 2] }; 3];
        let since = |(now, before): (&u64, &AtomicU64)| now - before.swap(*now, Relaxed);
        let [oldest, in_the_way, by_block] =
            [0, 1, 2].map(|how| [0, 1].map(|n| since((&soon[how][n], &SOON[how][n]))));
        if oldest[0] + in_the_way[0] + by_block[0] != 0 {
            log::log!(
                "monitor: in the same time, of one unit in a thousand that went to make room: {} of {} came again within some 10 s that nobody had used for longest, {} of {} that lay in the way of another, and {} of {} of which only a block did",
                oldest[1],
                oldest[0],
                in_the_way[1],
                in_the_way[0],
                by_block[1],
                by_block[0]
            );
        }
    }

    /// Cycles of the longest wait and of the longest stretch so far, and where the lock was held in that wait.
    #[cfg(feature = "selftest")]
    pub(crate) fn longest() -> (u64, Place, u64) {
        let (wait, place) = WAIT.so_far();
        (wait, place, STOOD.so_far().0)
    }

    /// A stretch that goes on has its beginning at the next look. For whoever knows that nobody looks.
    #[cfg(feature = "selftest")]
    pub(crate) fn forget() {
        STRETCH.iter().for_each(|word| word.store(0, Relaxed));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn who(cpu: u64, since: u64, slept: u64) -> Waiter {
        Waiter { cpu, since, slept }
    }

    /// The stand of 52 ms that these lines are for was a chain: no wait in it took more than 4.
    #[test]
    fn many_short_waits_of_several_vcpus_are_one_stretch() {
        let asleep = |_, _| false;
        let mut stretch = Stretch::default();
        for n in 0..13 {
            // Each begins before the one ahead of it has ended.
            let now = 1000 + 4 * n;
            stretch = stretch.goes_on(now, Some(70), who(n % 4, now - 5, 0), asleep);
            assert_eq!((stretch.since, stretch.last), (1000, now));
        }
    }

    #[test]
    fn a_stretch_ends_as_somebody_runs_arm_code_seen_or_not() {
        let awake = |_, _| true;
        let first = Stretch::default().goes_on(100, Some(8), who(1, 90, 0), awake);
        assert_eq!(first.since, 100, "what was before this look nobody knows");
        let seen = first.goes_on(200, None, who(1, 90, 0), awake);
        assert_eq!(seen, Stretch::default());
        assert_eq!(seen.goes_on(300, Some(10), who(1, 90, 0), awake).since, 300);
        let unseen = first.goes_on(300, Some(10), who(1, 90, 0), awake);
        assert_eq!(unseen.since, 300);
    }

    #[test]
    fn a_look_that_comes_late_makes_no_stretch_that_ends_before_it_begins() {
        let awake = |_, _| true;
        let first = Stretch::default().goes_on(5000, Some(8), who(1, 900, 0), awake);
        // vCPU 2 read the clock before vCPU 1 did, and had no CPU until now.
        for ways in [8, 9] {
            let late = first.goes_on(1000, Some(ways), who(2, 800, 0), awake);
            assert_eq!((late.since, late.last), (5000, 5000));
        }
    }

    #[test]
    fn time_in_which_all_slept_is_no_part_of_it() {
        let first = Stretch::default().goes_on(100, Some(8), who(1, 90, 5), |_, _| true);
        // vCPU 1 has gone to sleep since, and vCPU 2 has something to do from 700 on.
        let is_awake = |cpu, slept| (cpu, slept) != (1, 5);
        let next = first.goes_on(800, Some(8), who(2, 700, 0), is_awake);
        assert_eq!(next.since, 700);
        // It was awake before that one slept.
        let next = first.goes_on(800, Some(8), who(2, 95, 0), is_awake);
        assert_eq!(next.since, 100);
        // vCPU 1 is still at something that nobody waits for.
        let next = first.goes_on(800, Some(8), who(2, 700, 0), |_, _| true);
        assert_eq!(next.since, 100);
    }

    #[test]
    fn a_time_of_day_is_as_other_logs_write_it() {
        let ms = |ms: u64| std::format!("{}", Utc(ms * 1_000_000));
        assert_eq!(ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(ms(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(ms(1_798_549_515_203), "2026-12-29T13:05:15.203Z");
        assert_eq!(ms(1_798_761_599_999), "2026-12-31T23:59:59.999Z");
        assert_eq!(ms(4_107_542_400_000), "2100-03-01T00:00:00.000Z");
    }
}
