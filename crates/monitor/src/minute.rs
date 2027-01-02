//! A line a minute: for how much of it the vCPUs had something to do, and for how much the host had no CPU for them. Where macOS stutters
//! on somebody else's machine, this says whether the machine was full, and with whose work, as nothing else in a log does.
//! It also says how much of the heap is left and how large the largest block of that is: only after hours small pieces may lie everywhere, so
//! that large ones are [joined](crate::joined) from single frames, and how often somebody [waited](crate::apart::take) for one, and how long. And how much was left at the least: a heap that nearly ran out is no
//! different from others a moment later. And how often [frames for page tables](crate::tables::KERNELS_GIVEN_UP) ran out by the kernel's part of them:
//! a desktop as it begins has a sixth of them there and never gets to the half at which that goes. And how often a vCPU that didn't answer was
//! [thrown out](crate::patience::is_held) of the guest: thousands in a minute are a host that fetches the machine's memory from a disk.
//! And how often an instruction raised an [exception for a number](FLOATS), each of which costs some 0.7 us: 200,000 a minute were macOS's products of matrices.
//! A vCPU looks whether it is time as it rests, at its timer's interrupts, and if it is the monitor's own. So the line comes from a machine that is
//! busy with one thing for good as well, which is what somebody sends who takes it for dead. None comes if all vCPUs go on without any interrupt and the monitor has none of its own.
//! Two more behind it have what [waits for our own locks](crate::stands) came to, and how full the store for translated code is.
//!
//! Beside what all vCPUs did it says what the busiest one did: one of eight that has no moment of rest makes 13 % of all, which looks like a
//! machine with nothing to do, though a program may wait for that one alone. A thread that goes from one vCPU to another fills none of them.
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[cfg(all(target_os = "none", feature = "selftest"))]
pub(crate) use told::{SHORT, began, look_soon};
#[cfg(target_os = "none")]
pub(crate) use told::{look, next, resting};

/// So many instructions raised an exception that the CPU raises for a number.
#[cfg(target_os = "none")]
pub(crate) static FLOATS: AtomicU64 = AtomicU64::new(0);

/// What all vCPUs had together at some time.
struct Then {
    at: AtomicU64,
    rested: AtomicU64,
    /// In ns.
    stolen: AtomicU64,
}

impl Then {
    const fn new() -> Then {
        Then {
            at: AtomicU64::new(0),
            rested: AtomicU64::new(0),
            stolen: AtomicU64::new(0),
        }
    }

    fn set(&self, [at, rested, stolen]: [u64; 3]) {
        self.at.store(at, Relaxed);
        self.rested.store(rested, Relaxed);
        self.stolen.store(stolen, Relaxed);
    }

    /// The percent of the time since then that a vCPU had something to do which rested for so many cycles of it.
    fn share(&self, now: u64, rested: u64) -> u64 {
        100 - percent(
            rested.into(),
            now.saturating_sub(self.at.load(Relaxed)).into(),
        )
    }

    /// The percent of the time since then that all vCPUs had something to do, and that the host had no CPU for them.
    fn shares(&self, now: [u64; 3], cpus: u64, hz: u64) -> [u64; 2] {
        let then = [&self.at, &self.rested, &self.stolen].map(|was| was.load(Relaxed));
        let [took, rested, stolen] = [0, 1, 2].map(|i| now[i].saturating_sub(then[i]));
        let all = u128::from(took) * u128::from(cpus);
        [
            100 - percent(u128::from(rested), all),
            percent(u128::from(stolen) * u128::from(hz), all * 1_000_000_000),
        ]
    }
}

fn percent(part: u128, all: u128) -> u64 {
    (part * 100 / all.max(1)).min(100) as u64
}

/// For how many cycles a vCPU had nothing to do so far, spare work included. That one writes it, and any may read it.
///
/// While it rests this is what it had before less the time at which the rest began, as a number below zero: so one word says both, and a
/// rest counts while it goes on. Some go on for more than a minute.
struct Rested(AtomicU64);

impl Rested {
    const fn new() -> Rested {
        Rested(AtomicU64::new(0))
    }

    fn begins(&self, now: u64) {
        self.0
            .store(self.0.load(Relaxed).wrapping_sub(now), Relaxed);
    }

    fn ends(&self, now: u64) {
        self.0.store(self.until(now), Relaxed);
    }

    fn until(&self, now: u64) -> u64 {
        let own = self.0.load(Relaxed);
        if own.cast_signed() >= 0 {
            return own;
        }
        // Below zero if it began behind `now`, which another vCPU read.
        own.wrapping_add(now).cast_signed().max(0).cast_unsigned()
    }
}

#[cfg(target_os = "none")]
mod told {
    #[cfg(feature = "selftest")]
    use core::sync::atomic::AtomicBool;
    use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

    use super::{FLOATS, Rested, Then};
    use crate::frames::FRAME;
    use crate::percpu::me;
    use crate::{apart, heap, hearing, log, patience, stands, start, tables, x86};

    static RESTED: [Rested; abi::MAX_CPUS as usize] =
        [const { Rested::new() }; abi::MAX_CPUS as usize];
    /// What each had as the minute began.
    static BEFORE: [AtomicU64; abi::MAX_CPUS as usize] =
        [const { AtomicU64::new(0) }; abi::MAX_CPUS as usize];

    /// When to look again; how the minute and the second began, which is longer where nobody looks; and the most that the host took of one.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static MINUTE: Then = Then::new();
    static SECOND: Then = Then::new();
    static WORST: AtomicU64 = AtomicU64::new(0);

    /// Does `rest`, in which this vCPU has nothing to do.
    pub(crate) fn resting<T>(rest: impl FnOnce() -> T) -> T {
        let own = &RESTED[me().number as usize];
        own.begins(x86::rdtsc());
        let found = rest();
        own.ends(x86::rdtsc());
        found
    }

    /// When somebody has to [`look`] again at the latest. 0: nobody has yet.
    pub(crate) fn next() -> u64 {
        match MINUTE.at.load(Relaxed) {
            0 => 0,
            began => NEXT.load(Relaxed).max(began + length()),
        }
    }

    fn length() -> u64 {
        #[cfg(feature = "selftest")]
        if SHORT.load(Relaxed) {
            return 0;
        }
        60 * start::boot().tsc_hz
    }

    /// Has a minute be over at once.
    #[cfg(feature = "selftest")]
    pub(crate) static SHORT: AtomicBool = AtomicBool::new(false);

    /// Has the next one who looks do so, however long ago the last look was.
    #[cfg(feature = "selftest")]
    pub(crate) fn look_soon() {
        NEXT.store(1, Relaxed);
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn began() -> u64 {
        MINUTE.at.load(Relaxed)
    }

    /// Looks once a second, and says it once a minute. Not for the handler of an interrupt.
    pub(crate) fn look() {
        let (now, second) = (x86::rdtsc(), start::boot().tsc_hz);
        let next = NEXT.load(Relaxed);
        let is_mine = || NEXT.compare_exchange(next, now + second, Relaxed, Relaxed);
        if now < next || is_mine().is_err() {
            return;
        }
        let cpus = start::boot().cpus;
        // Only the guest's: one of our own never rests by this.
        let each = || RESTED.iter().take(cpus as usize).map(|of| of.until(now));
        let rested = each().sum();
        let stolen = (0..cpus).map(patience::stolen_from).sum();
        let all = [now, rested, stolen];
        // How long the one rested that did so least since the last time that this was asked.
        let least = || {
            let since = |(rested, before): (u64, &AtomicU64)| {
                rested.saturating_sub(before.swap(rested, Relaxed))
            };
            each().zip(&BEFORE).map(since).min().unwrap_or(0)
        };
        if next == 0 {
            SECOND.set(all);
            MINUTE.set(all);
            least();
            return;
        }
        let [_, taken] = SECOND.shares(all, cpus.into(), second);
        SECOND.set(all);
        let worst = WORST.load(Relaxed).max(taken);
        if now < MINUTE.at.load(Relaxed) + length() {
            WORST.store(worst, Relaxed);
            return;
        }
        let [busy, taken] = MINUTE.shares(all, cpus.into(), second);
        let busiest = MINUTE.share(now, least());
        MINUTE.set(all);
        WORST.store(0, Relaxed);
        let kib = |frames: u64| frames * FRAME / 1024;
        let [left, least, largest] = heap::stands().map(kib);
        let [joined, waits, longest] = apart::stands();
        log::log!(
            "monitor: the minute until {} ms after the start: the vCPUs had something to do for {busy} % of it, the busiest one for {busiest} %, and the host had no CPU for them for {taken} %, {worst} % in the worst second; the heap has {left} KiB left and had {least} at the least, the largest block {largest} KiB, and {} KiB are in large pieces of single frames, whose addresses were waited for {waits} times, {} ms at most; vCPUs gave up the kernel's half of their page tables {} times so far, and were thrown out of the guest as they didn't answer {} times; {} instructions raised an exception for a number",
            hearing::since_start(),
            kib(joined),
            longest * 1000 / second,
            tables::KERNELS_GIVEN_UP.load(Relaxed),
            patience::THROWN_OUT.load(Relaxed),
            FLOATS.load(Relaxed)
        );
        stands::tell();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shares_are_of_the_time_of_all_vcpus() {
        let then = Then::new();
        then.set([1_000, 500, 7]);
        // Two seconds of four vCPUs at 1 kHz: six of the eight at rest, and one without a CPU.
        let now = [3_000, 6_500, 1_000_000_007];
        assert_eq!(then.shares(now, 4, 1_000), [25, 12]);
    }

    #[test]
    fn a_rest_that_began_before_the_minute_makes_no_share_of_less_than_nothing() {
        let then = Then::new();
        then.set([1_000, 0, 0]);
        assert_eq!(then.shares([2_000, 9_000, 0], 1, 1_000), [0, 0]);
        assert_eq!(then.shares([1_000, 0, 0], 1, 1_000), [100, 0]);
    }

    #[test]
    fn the_busiest_has_a_share_of_its_own_time() {
        let then = Then::new();
        then.set([1_000, 500, 0]);
        assert_eq!(then.share(3_000, 0), 100);
        assert_eq!(then.share(3_000, 500), 75);
        assert_eq!(then.share(3_000, 2_001), 0);
    }

    #[test]
    fn a_rest_counts_while_it_goes_on() {
        let rested = Rested::new();
        assert_eq!(rested.until(50), 0);
        rested.begins(100);
        // By one who read the time before.
        assert_eq!(rested.until(99), 0);
        assert_eq!(rested.until(160), 60);
        rested.ends(200);
        assert_eq!(rested.until(900), 100);
        rested.begins(1_000);
        assert_eq!(rested.until(1_005), 105);
        rested.ends(1_010);
        assert_eq!(rested.until(5_000), 110);
    }
}
