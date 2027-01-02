//! One vCPU alone in ARM code, for a pair of exclusives that something [comes between](state::Cpu::BETWEEN).
//!
//! What such a pair has read in between may be out of date though the value at its own address is not: docs/interfaces/host.md,
//! "Exclusives". So its store fails once, and from then on the others are kept out of ARM code and from what is stored by hand, until the
//! store of the program's next try is done. That one has seen nothing but what stands.
//!
//! **Nobody is kept out for long.** The program may never try again, or its thread may have lost its vCPU. So whoever waits ends it once
//! [`WHOLE`] is over, which has room for a few hundred such tries, or the host has put that vCPU off its CPU, and the next such store, which can't know what
//! has happened since, fails once more. Where nobody waits, it lasts for as long as nobody does.
//!
//! **It lasts longer where the others come out late.** Half of [`WHOLE`] is for that, and most take a few microseconds. But a host that is a virtual
//! machine itself may need more for each interrupt to a vCPU, and then every try would end too early, for good. So each that did
//! doubles the time of the next, up to [`MOST`], unless it was the one who waits that had no CPU, and one that needed little of it takes a step back. Once all are out, what is left is [`WHOLE`] again.
//!
//! **Nor often for nothing.** Each time has its [price](PRICE), by its length, which who gets its store done has back. With [`AHEAD`] of it owed no such store keeps anybody out:
//! it only fails, as ARM lets it, until enough time is over. So all programs together, whatever they do, keep the others out in vain for
//! a twentieth of any 10 ms at most while the others come out in time, and in the long run for half of that, however late they come.
//! A vCPU that never came out would have each such store fail, one try in half a second.
//!
//! **One at a time**, for all addresses. A second vCPU that asks meanwhile gets no answer but that its store has failed, and waits like the
//! others as it goes back in. So nobody who keeps others out waits for one who does.
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use crate::lock::step;

#[cfg(target_os = "none")]
pub(crate) use here::*;

#[cfg(all(test, not(target_os = "none")))]
mod tests;

/// It is not to be ended by others: he is storing.
const FIRM: u64 = 1 << 7;
const WHO: u64 = FIRM - 1;

/// For so long, in 100 us, one vCPU keeps the others out at most, while they come out in time.
const WHOLE: u64 = 1;
/// The most that this is doubled: half of 12.8 ms for the others to come out. On a sound host that is a virtual machine itself 2.7 ms was the longest that
/// an interrupt took.
const MOST: u64 = 7;
/// What that costs if nothing comes of it, for each 100 us of it.
const PRICE: u64 = 40;
/// Who had no CPU any more has the price back for the time that was left, but for this part of 100 us: the others had to come out and go back in.
const TO_COME_BACK: u64 = 10;
/// Who owes no more than this may do it: three times one after the other, and then once in each [`PRICE`].
const AHEAD: u64 = 2 * PRICE;

/// Every entry into translated code loads the first, so nothing that others write often is beside it.
#[repr(align(128))]
struct Alone {
    /// Who keeps the others out: his number and 1, [`FIRM`], and from bit 8 on when others may end that, by the counter. 0: nobody.
    ///
    /// Whoever begins stores this first and then looks who is inside, and whoever goes in says that first and then looks here.
    whose: AtomicU64,
    /// By the counter, when all is paid for.
    owed: AtomicU64,
    /// How often the time for the others to come out is doubled.
    longer: AtomicU64,
    /// What the last one has paid, by the counter. Whoever has begun writes it a moment later. Should somebody else have begun in between, one of the two has
    /// the other's price back, which is no more than a try too many or too few.
    paid: AtomicU64,
}

/// The counter, and how much of it 100 us are.
#[derive(Clone, Copy)]
struct Time {
    now: u64,
    unit: u64,
}

fn owns(word: u64, cpu: usize) -> bool {
    word & WHO == cpu as u64 + 1
}

/// For how long nobody may end it yet: 0 from then on.
fn left(word: u64, time: Time) -> u64 {
    // The counter's highest bits are not there, and the difference is right without them. One that ends later than any can is from before
    // the counter was set back.
    let left = (word & !0xff).wrapping_sub(time.now << 8).cast_signed() >> 8;
    let left = u64::try_from(left).unwrap_or(0);
    if left <= (WHOLE << MOST) * time.unit {
        left
    } else {
        0
    }
}

/// Whether whoever waits may end it now.
fn may_be_ended(word: u64, time: Time) -> bool {
    word & FIRM == 0 && left(word, time) == 0
}

impl Alone {
    const fn new() -> Alone {
        Alone {
            whose: AtomicU64::new(0),
            owed: AtomicU64::new(0),
            longer: AtomicU64::new(0),
            paid: AtomicU64::new(0),
        }
    }

    #[inline(always)]
    fn is_anothers(&self, cpu: usize) -> bool {
        step();
        let word = self.whose.load(SeqCst);
        word != 0 && !owns(word, cpu)
    }

    fn is_own(&self, cpu: usize) -> bool {
        step();
        owns(self.whose.load(SeqCst), cpu)
    }

    /// Whom `cpu` has to wait for, by number, if anybody keeps it out. `has_no_cpu`: whether the host has put that vCPU off its CPU. Nobody waits until it has
    /// one again, but for a store that has begun.
    fn waits_for(&self, cpu: usize, time: Time, has_no_cpu: impl Fn(u32) -> bool) -> Option<u32> {
        step();
        let word = self.whose.load(SeqCst);
        if word == 0 || owns(word, cpu) {
            return None;
        }
        let other = (word & WHO) as u32 - 1;
        if may_be_ended(word, time) {
            self.end(word);
        } else if word & FIRM == 0 && has_no_cpu(other) && self.end(word) {
            // It was no fault of the program's, and with other work on the host most tries may end so. What it has cost the others is by the clock.
            let left = left(word, time);
            self.has_back(PRICE * left.saturating_sub(time.unit / TO_COME_BACK));
        }
        Some(other)
    }

    /// If another one has begun since, that goes on. Whether this was the one that ended it.
    fn end(&self, word: u64) -> bool {
        step();
        self.whose.compare_exchange(word, 0, SeqCst, SeqCst).is_ok()
    }

    /// Whether it is time to pay for one more that is `longer`, which it does.
    fn pays(&self, Time { now, unit }: Time, longer: u64) -> bool {
        step();
        let pays = |owed: u64| {
            // More than anybody can owe is from before the counter was set back.
            let most = (AHEAD + (PRICE << MOST)) * unit;
            let owes = Some(owed.saturating_sub(now)).filter(|&owes| owes <= most);
            let owes = owes.unwrap_or(0);
            (owes <= AHEAD * unit).then_some(now + owes + (PRICE << longer) * unit)
        };
        (self.owed.try_update(SeqCst, SeqCst, pays)).is_ok()
    }

    fn has_back(&self, price: u64) {
        step();
        self.owed.fetch_sub(price, SeqCst);
    }

    /// Keeps the others out from now on: what [`Alone::end`] takes. Those that are inside still have to come out, in half of the time, which is
    /// doubled so many times.
    fn begin(&self, cpu: usize, time: Time, longer: u64) -> Option<u64> {
        step();
        if self.whose.load(SeqCst) != 0 || !self.pays(time, longer) {
            return None;
        }
        let word = (time.now + (WHOLE << longer) * time.unit) << 8 | (cpu as u64 + 1);
        step();
        if self
            .whose
            .compare_exchange(0, word, SeqCst, SeqCst)
            .is_err()
        {
            self.has_back((PRICE << longer) * time.unit);
            return None;
        }
        step();
        self.paid.store((PRICE << longer) * time.unit, SeqCst);
        Some(word)
    }

    /// Keeps the others out from now on, if `all_out` sees to it that they are, before what it is given says that it is too late for that. Not if another
    /// vCPU does so, or too much is owed. For how long it kept them out so far, if it began, and whether they are. `lost`: for how long this vCPU had no CPU itself so
    /// far, which is no lateness of the others.
    fn keep_others_out(
        &self,
        cpu: usize,
        clock: impl Fn() -> Time,
        lost: impl Fn() -> u64,
        all_out: impl FnOnce(&dyn Fn() -> bool) -> bool,
    ) -> Option<(u64, bool)> {
        let began = clock();
        step();
        let longer = self.longer.load(SeqCst);
        let word = self.begin(cpu, began, longer)?;
        let (had_lost, took) = (lost(), || clock().now.saturating_sub(began.now));
        // The rest is for the try.
        let half = (WHOLE << longer) * began.unit / 2;
        let are_out = all_out(&|| took() < half);
        let took = took();
        let late = took.saturating_sub(lost().saturating_sub(had_lost));
        let next = match longer {
            _ if late >= half => (longer + 1).min(MOST),
            1.. if took < half / 4 => longer - 1,
            _ => longer,
        };
        if next != longer {
            step();
            self.longer.store(next, SeqCst);
        }
        if !are_out {
            if !self.end(word) {
                // Somebody who waited has ended it, who knows when: nobody waits for longer than this.
                return Some((took.min((WHOLE << longer) * began.unit), false));
            }
        } else if longer != 0 || took >= half {
            // Nobody goes in before the word is another one, so they are out in between as well.
            let ends = began.now + took + WHOLE * began.unit;
            let new = ends << 8 | word & 0xff;
            // For what it is longer by it pays as well, or whoever ends it early would give back too much.
            let more = PRICE * ends.saturating_sub(began.now + (WHOLE << longer) * began.unit);
            step();
            self.owed.fetch_add(more, SeqCst);
            step();
            self.paid.fetch_add(more, SeqCst);
            step();
            if (self.whose)
                .compare_exchange(word, new, SeqCst, SeqCst)
                .is_err()
            {
                self.has_back(more);
            }
        }
        Some((took, are_out))
    }

    fn is_kept(&self, cpu: usize) -> bool {
        step();
        let word = self.whose.load(SeqCst);
        step();
        // It is his alone, and FIRM only between two calls of his that nothing comes between.
        owns(word, cpu)
            && (self.whose)
                .compare_exchange(word, word | FIRM, SeqCst, SeqCst)
                .is_ok()
    }

    fn done(&self) {
        step();
        let paid = self.paid.load(SeqCst);
        step();
        self.whose.store(0, SeqCst);
        self.has_back(paid);
    }
}

#[cfg(target_os = "none")]
mod here {
    use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

    use super::{Alone, Time, WHO, WHOLE};
    use crate::{patience, start, x86};

    const _: () = assert!((abi::MAX_CPUS as u64) < WHO);

    static ALONE: Alone = Alone::new();

    /// For the log: how often one began to keep the others out since the last line, for how long in all and at the longest, and when the one began that hasn't
    /// said yet that it is done, or 0.
    static TIMES: AtomicU64 = AtomicU64::new(0);
    static KEPT: AtomicU64 = AtomicU64::new(0);
    static LONGEST: AtomicU64 = AtomicU64::new(0);
    static SINCE: AtomicU64 = AtomicU64::new(0);

    /// How often a vCPU was alone for a pair since this was last asked, for how many cycles, and for how many at the longest.
    pub(crate) fn taken() -> [u64; 3] {
        [&TIMES, &KEPT, &LONGEST].map(|sum| sum.swap(0, Relaxed))
    }

    fn kept(took: u64) {
        KEPT.fetch_add(took, Relaxed);
        LONGEST.fetch_max(took, Relaxed);
    }

    /// The last one is over, `ended` now or by whoever waited for it.
    fn note(ended: Option<Time>) {
        let since = SINCE.swap(0, Relaxed);
        if since != 0 {
            kept(ended.map_or(WHOLE * time().unit, |time| time.now.saturating_sub(since)));
        }
    }

    fn time() -> Time {
        Time {
            now: x86::rdtsc(),
            unit: start::boot().tsc_hz / 10_000,
        }
    }

    fn lost() -> u64 {
        patience::stolen() / 1000 * (start::boot().tsc_hz / 1_000_000)
    }

    /// Whether another vCPU than this keeps it out.
    #[inline(always)]
    pub(crate) fn is_anothers(cpu: usize) -> bool {
        ALONE.is_anothers(cpu)
    }

    /// Whether this vCPU keeps the others out.
    pub(crate) fn is_own(cpu: usize) -> bool {
        ALONE.is_own(cpu)
    }

    /// Waits until no other vCPU keeps this one out. It is in no ARM code, and says so to whoever asks.
    #[cold]
    pub(crate) fn wait(cpu: usize) {
        while let Some(other) = ALONE.waits_for(cpu, time(), patience::is_put_off) {
            patience::pause_for(|cpu| cpu == other);
        }
    }

    /// This vCPU has kept the others out since [`keep_others_out`], and nobody will end it before [`done`].
    pub(crate) fn is_kept(cpu: usize) -> bool {
        ALONE.is_kept(cpu)
    }

    /// Keeps the others out from now on, if `all_out` sees to it that they are before what it is given says that it is too late for that. Not if another
    /// vCPU does so, or too much is owed.
    pub(crate) fn keep_others_out(cpu: usize, all_out: impl FnOnce(&dyn Fn() -> bool) -> bool) {
        let Some((took, are_out)) = ALONE.keep_others_out(cpu, time, lost, all_out) else {
            return;
        };
        // The last one, which hasn't said that it is done.
        note(None);
        TIMES.fetch_add(1, Relaxed);
        if are_out {
            SINCE.store(x86::rdtsc() - took, Relaxed);
        } else {
            kept(took);
        }
    }

    /// The store is done.
    pub(crate) fn done() {
        let time = time();
        note(Some(time));
        ALONE.done();
    }

    /// Others may end it once its time is over, but not from the moment that the store has begun.
    #[expect(clippy::disallowed_methods, reason = "it waits for its own clock")]
    #[cfg(feature = "selftest")]
    pub(crate) fn selftest(cpu: usize) {
        use super::may_be_ended;
        use core::sync::atomic::Ordering::SeqCst;
        let may_be_ended = || may_be_ended(ALONE.whose.load(SeqCst), time());
        keep_others_out(cpu, |_| true);
        while !may_be_ended() {
            core::hint::spin_loop();
        }
        assert!(is_kept(cpu), "nobody ended it");
        assert!(!may_be_ended(), "its store has begun");
        done();
        assert!(!is_kept(cpu), "it is done");
        keep_others_out(cpu, |goes_on| {
            while goes_on() {
                core::hint::spin_loop();
            }
            false
        });
        assert!(!is_kept(cpu), "they didn't come out in time");
    }
}
