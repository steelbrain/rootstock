//! A vCPU without work: how it [waits](rest) until there is some, how others [tell](call) it, and the timer it sets
//! for that.
//!
//! `hlt` and the interrupt that ends it both leave the virtual machine, some 3 us together, and the CPU may have gone to
//! a sleep of its own that takes 15 us more to end. So a vCPU first watches a [`Word`] of its own, for as long as its
//! last waits make likely that this one ends in that time, and who has something for it writes there in place of an
//! interrupt. The CPU waits at that word without running anything, and its other thread has the core meanwhile.
//!
//! A step missed here is a vCPU that sleeps on though it has something to do, until whatever comes next: nothing breaks,
//! and everything is late. So all of it asks its CPU through [`Cpu`], and `tests` has one that takes turns with others.
use core::sync::atomic::{
    AtomicBool, AtomicU32, AtomicU64,
    Ordering::{Relaxed, SeqCst},
    fence,
};

use crate::lock::step;

#[cfg(all(test, not(target_os = "none")))]
mod tests;

/// The vCPU's own CPU. Interrupts come only in [`wait`](Cpu::wait) and [`halt`](Cpu::halt), or in ARM code.
pub(crate) trait Cpu {
    /// The time-stamp counter, in which all times are.
    fn now(&self) -> u64;
    /// When the timer's interrupt was last asked for, or 0 if it has come since or isn't to come.
    fn timer(&self) -> u64;
    /// Asks for the timer's interrupt at `at`; 0 takes the wish back, but not an interrupt that already waits.
    fn set_timer(&self, at: u64);
    /// How many interrupts this vCPU has taken, and how many of them were the timer's.
    fn taken(&self) -> (u64, u64);
    /// The interrupts since the vCPU last attended to them, a bit each.
    fn marks(&self) -> u32;
    fn set_marks(&self, marks: u32);
    /// The mark of the interrupt that has a vCPU look for work.
    const LOOK: u32;
    /// The vCPU is to attend to its marks before it goes on in ARM code. An interrupt says so too.
    fn note(&self);
    /// Whether it was to, and no more.
    fn take_noted(&self) -> bool;
    /// Waits while `word` holds `value`, until `end` or an interrupt has been handled, or for less.
    fn wait(&self, word: &AtomicU32, value: u32, end: u64);
    /// Sleeps until an interrupt has been handled.
    fn halt(&self);
    /// The same for want of work.
    fn sleep(&self) {
        self.halt();
    }
    /// Whether another vCPU has something to do but no CPU.
    fn is_wanted(&self) -> bool;
    /// For how long a vCPU watches at least and at most. Nothing: it never does.
    fn watches(&self) -> (u64, u64);
    /// A moment for which it doesn't matter who has the CPU: some switches from one thread to another.
    fn moment(&self) -> u64;
}

/// Runs what a vCPU needs no CPU for, though it may have one: a wait for work, or work that can wait. `asleep` tells the others so. Such work
/// may have to nap for a lock, and is what it was behind that.
pub(crate) fn without_need(asleep: &AtomicBool, wait: impl FnOnce()) {
    let was = asleep.load(Relaxed);
    asleep.store(true, Relaxed);
    wait();
    asleep.store(was, Relaxed);
}

/// The vCPU doesn't look at its word: it takes an interrupt to have it look for work.
const AWAY: u32 = 0;
const WATCHES: u32 = 1;
/// It watched, and somebody has something for it.
const CALLED: u32 = 2;

/// What a vCPU watches.
pub(crate) struct Word {
    word: AtomicU32,
    /// For how long it does the next time. Only its own vCPU uses it.
    length: AtomicU64,
}

impl Word {
    pub(crate) const fn new() -> Word {
        Word {
            word: AtomicU32::new(AWAY),
            length: AtomicU64::new(0),
        }
    }
}

/// Tells those of `cpus`, a bit each by number, that watch their words. Gives those that need an interrupt.
pub(crate) fn call<'a>(cpus: u64, words: impl Iterator<Item = &'a Word>) -> u64 {
    // What they are to find is written before their words are read. A watcher does it the other way round.
    fence(SeqCst);
    let mut rest = cpus;
    for (cpu, Word { word, .. }) in words.enumerate() {
        if cpus >> cpu & 1 == 0 {
            continue;
        }
        step();
        if word.load(Relaxed) == AWAY {
            continue;
        }
        step();
        let was = word.compare_exchange(WATCHES, CALLED, SeqCst, SeqCst);
        if let Ok(_) | Err(CALLED) = was {
            rest &= !(1 << cpu);
        }
    }
    rest
}

/// Waits until `look` has found something. It is asked now, and after every interrupt and call; it attends to the marks
/// first. If it finds nothing, it says when the timer is to come, or 0.
///
/// With what has been found the vCPU need not attend to its marks again. Whether there is an ARM interrupt to take is for
/// the caller to ask.
///
/// Before it sleeps the vCPU has `spare` do a little of what can wait and let interrupts in, as long as there is any: that
/// says whether there was. Interrupts may have come in either case. Whoever has something for it waits for one such piece at most.
///
/// It watches for as long as its last waits make likely, or for `least` if that is longer. With a `least` it also looks as the timer is to come,
/// which isn't set while it watches.
pub(crate) fn rest<T>(
    cpu: &impl Cpu,
    (own, least): (&Word, u64),
    mut look: impl FnMut() -> Result<T, u64>,
    mut spare: impl FnMut() -> bool,
) -> T {
    let mut watch = Watch::new(cpu, own, least);
    loop {
        // The look is for all that has come so far. So whoever finds something goes on without another one for the same,
        // but for what comes meanwhile.
        cpu.take_noted();
        match look() {
            Ok(found) => {
                watch.end();
                return found;
            }
            Err(timer) => {
                // Without a `least` the watch is over soon anyway. The sleep has its timer in any case.
                let end = if least == 0 { 0 } else { timer };
                if !cpu.take_noted() && !watch.on(end) {
                    // One that comes too early would wake a CPU for nothing.
                    if cpu.timer() != timer {
                        cpu.set_timer(timer);
                    }
                    // Not before: a short wait is not to pay for it.
                    // On the way to its `false` it may have waited for a lock, and let interrupts in: nobody sends these again.
                    if !spare() && !cpu.take_noted() {
                        cpu.sleep();
                    }
                }
            }
        }
    }
}

/// One wait, from before the first look.
struct Watch<'a, C> {
    cpu: &'a C,
    own: &'a Word,
    since: u64,
    /// When it stops to watch and sleeps; 0 once it doesn't watch.
    until: u64,
}

impl<'a, C: Cpu> Watch<'a, C> {
    fn new(cpu: &'a C, own: &'a Word, least: u64) -> Self {
        let (since, length) = (cpu.now(), own.length.load(Relaxed).max(least));
        if length != 0 {
            step();
            own.word.swap(WATCHES, SeqCst);
        }
        let until = if length == 0 { 0 } else { since + length };
        Watch {
            cpu,
            own,
            since,
            until,
        }
    }

    /// After a look that found nothing: watches until there may be something, as at the time of the `timer` if that isn't 0, or gives `false`
    /// when the vCPU is to sleep.
    fn on(&mut self, timer: u64) -> bool {
        if self.until == 0 {
            return false;
        }
        let word = &self.own.word;
        while !self.cpu.is_wanted() {
            let now = self.cpu.now();
            if now >= self.until {
                break;
            }
            if timer != 0 && now >= timer {
                return true;
            }
            let (interrupts, _) = self.cpu.taken();
            // Not longer than a moment, to see whether somebody else needs the CPU by then.
            let end = self.until.min(now + self.cpu.moment());
            let end = if timer == 0 { end } else { end.min(timer) };
            self.cpu.wait(word, WATCHES, end);
            step();
            if word.load(Relaxed) != WATCHES {
                self.called();
                step();
                word.swap(WATCHES, SeqCst);
                return true;
            }
            if self.cpu.taken().0 != interrupts {
                return true;
            }
        }
        self.stop()
    }

    /// Doesn't watch any more. Whether somebody has called since the last look.
    fn stop(&mut self) -> bool {
        self.until = 0;
        step();
        let called = self.own.word.swap(AWAY, SeqCst) == CALLED;
        if called {
            self.called();
        }
        called
    }

    /// The same as if the interrupt had come.
    fn called(&self) {
        self.cpu.set_marks(self.cpu.marks() | C::LOOK);
    }

    /// The wait is over.
    fn end(mut self) {
        if self.until != 0 && self.stop() {
            self.cpu.note();
        }
        let waited = self.cpu.now() - self.since;
        let length = next(self.own.length.load(Relaxed), waited, self.cpu.watches());
        self.own.length.store(length, Relaxed);
    }
}

/// For how long to watch after a wait of `waited` in which it was for `length`: twice as long if that wait was so short that
/// watching would have done, and half as long if not. After one that was much longer it doesn't watch at all: vCPUs without
/// work sleep for milliseconds, wake for a moment, and are to use no CPU for the next sleep.
fn next(length: u64, waited: u64, (least, most): (u64, u64)) -> u64 {
    if waited < most {
        (2 * length).clamp(least, most)
    } else if waited >= 5 * most || length < 2 * least {
        0
    } else {
        length / 2
    }
}

/// Asks for the timer's interrupt at `at` or earlier: as kernels mostly put their next deadline off, what is asked for
/// already often does. Whoever is told looks at the clock, and asks again.
pub(crate) fn deadline_by(cpu: &impl Cpu, at: u64) {
    let set = cpu.timer();
    if set == 0 || at < set {
        cpu.set_timer(at);
    }
}

/// Leaves the CPU to others for a moment, or until an interrupt comes. The timer still comes when it was to. Interrupts are off
/// before and after, or the nap's own could come before its sleep.
///
/// Where another interrupt comes at about its end, the vCPU may be told of the timer before that is due, by the nap's own: taken beside
/// the other one, or waiting behind the nap. As with [`deadline_by`], whoever is told looks at the clock, and asks again.
pub(crate) fn nap(cpu: &impl Cpu) {
    let until = cpu.now() + cpu.moment();
    let before = cpu.timer();
    if before != 0 && before <= until {
        cpu.halt();
        return;
    }
    let (marks, noted, (all, timer)) = (cpu.marks(), cpu.take_noted(), cpu.taken());
    cpu.set_timer(until);
    cpu.halt();
    // If the host kept the vCPU from running until the other deadline had passed as well, the nap's interrupt is as good
    // as that one's: it has been told, or waits to be taken.
    if before != 0 && cpu.now() >= before {
        return;
    }
    if cpu.timer() != before {
        cpu.set_timer(before);
    }
    // The timer's interrupt was the nap's own, so nobody is to be told of it.
    if cpu.taken() == (all + 1, timer + 1) {
        cpu.set_marks(marks);
        cpu.take_noted();
    }
    if noted {
        cpu.note();
    }
}
