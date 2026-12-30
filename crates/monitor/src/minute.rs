//! A line a minute: for how much of it the vCPUs had something to do, and for how much the host had no CPU for them. Where macOS stutters
//! on somebody else's machine, this says whether the machine was full, and with whose work, as nothing else in a log does.
//! It also says how much of the heap is left and how large the largest block of that is: only after hours small pieces may lie everywhere, so
//! that large ones are [joined](crate::joined) from single frames, and how often somebody [waited](crate::apart::take) for one, and how long. And how much was left at the least: a heap that nearly ran out is no
//! different from others a moment later. And how often [frames for page tables](crate::tables::KERNELS_GIVEN_UP) ran out by the kernel's part of them:
//! a desktop as it begins has a sixth of them there and never gets to the half at which that goes. And how often a vCPU that didn't answer was
//! [thrown out](crate::patience::is_held) of the guest: thousands in a minute are a host that fetches the machine's memory from a disk.
//! And how often an instruction raised an [exception for a number](FLOATS), each of which costs some 0.7 us: 200,000 a minute were macOS's products of matrices.
//! Two more behind it have what [waits for our own locks](crate::stands) came to, and how full the store for translated code is.
//!
//! A vCPU that begins to rest adds nothing until it is over, so a minute may lack up to one rest of each.
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[cfg(target_os = "none")]
pub(crate) use told::{look, resting};

/// So many instructions raised an exception that the CPU raises for a number.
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

    /// The percent of the time since then that all vCPUs had something to do, and that the host had no CPU for them.
    fn shares(&self, now: [u64; 3], cpus: u64, hz: u64) -> [u64; 2] {
        let then = [&self.at, &self.rested, &self.stolen].map(|was| was.load(Relaxed));
        let [took, rested, stolen] = [0, 1, 2].map(|i| now[i].saturating_sub(then[i]));
        let all = u128::from(took) * u128::from(cpus);
        let percent = |part: u128, all: u128| (part * 100 / all.max(1)).min(100) as u64;
        [
            100 - percent(u128::from(rested), all),
            percent(u128::from(stolen) * u128::from(hz), all * 1_000_000_000),
        ]
    }
}

#[cfg(target_os = "none")]
mod told {
    use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

    use super::{FLOATS, Then};
    use crate::frames::FRAME;
    use crate::percpu::me;
    use crate::{apart, heap, hearing, log, patience, stands, start, tables, x86};

    /// For how many cycles each vCPU had nothing to do so far, spare work included. Each writes its own.
    static RESTED: [AtomicU64; abi::MAX_CPUS as usize] =
        [const { AtomicU64::new(0) }; abi::MAX_CPUS as usize];

    /// When to look again; how the minute and the second began; how many seconds there were, and the most that the host took of one.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static MINUTE: Then = Then::new();
    static SECOND: Then = Then::new();
    static SECONDS: AtomicU64 = AtomicU64::new(0);
    static WORST: AtomicU64 = AtomicU64::new(0);

    /// Does `rest`, in which this vCPU has nothing to do.
    pub(crate) fn resting<T>(rest: impl FnOnce() -> T) -> T {
        let from = x86::rdtsc();
        let found = rest();
        let own = &RESTED[me().number as usize];
        own.store(own.load(Relaxed) + x86::rdtsc() - from, Relaxed);
        found
    }

    /// Looks once a second, and says it once a minute. For a vCPU without work.
    pub(crate) fn look() {
        let (now, second) = (x86::rdtsc(), start::boot().tsc_hz);
        let next = NEXT.load(Relaxed);
        let is_mine = || NEXT.compare_exchange(next, now + second, Relaxed, Relaxed);
        if now < next || is_mine().is_err() {
            return;
        }
        let cpus = start::boot().cpus;
        let rested = RESTED.iter().map(|of| of.load(Relaxed)).sum();
        let stolen = (0..cpus).map(patience::stolen_from).sum();
        let all = [now, rested, stolen];
        if next == 0 {
            SECOND.set(all);
            MINUTE.set(all);
            return;
        }
        let [_, taken] = SECOND.shares(all, cpus.into(), second);
        SECOND.set(all);
        let worst = WORST.load(Relaxed).max(taken);
        let seconds = SECONDS.load(Relaxed) + 1;
        if seconds < 60 {
            WORST.store(worst, Relaxed);
            SECONDS.store(seconds, Relaxed);
            return;
        }
        let [busy, taken] = MINUTE.shares(all, cpus.into(), second);
        MINUTE.set(all);
        WORST.store(0, Relaxed);
        SECONDS.store(0, Relaxed);
        let kib = |frames: u64| frames * FRAME / 1024;
        let [left, least, largest] = heap::stands().map(kib);
        let [joined, waits, longest] = apart::stands();
        log::log!(
            "monitor: the minute until {} ms after the start: the vCPUs had something to do for {busy} % of it, and the host had no CPU for them for {taken} %, {worst} % in the worst second; the heap has {left} KiB left and had {least} at the least, the largest block {largest} KiB, and {} KiB are in large pieces of single frames, whose addresses were waited for {waits} times, {} ms at most; vCPUs gave up the kernel's half of their page tables {} times so far, and were thrown out of the guest as they didn't answer {} times; {} instructions raised an exception for a number",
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
}
