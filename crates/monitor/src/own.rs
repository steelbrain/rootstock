//! The monitor's own vCPU, of which the ARM system is never told: it does the work of [`idle`], for which the others have no time while
//! they all have something to do. docs/interfaces.md says what it may do and what the VMM has to do with it.
//!
//! It has an [area](crate::percpu) and stacks as the others have, and nothing else that is by vCPU. Nobody waits for it: it has no place in
//! the cache, which has it away for good.
use core::sync::atomic::{
    AtomicBool,
    Ordering::{Relaxed, SeqCst},
    fence,
};

use crate::budget::Budget;
use crate::rest::Cpu;
use crate::start::boot;
use crate::x86::rdtsc;
use crate::{apart, apic, better, host, idle, log, minute, patience, percpu, system};

/// While the host has no CPU to spare, or nothing is made yet, it looks so many times a second whether that is over.
const LOOKS: u64 = 200;

/// For how many such vCPUs there is work, which the image's header tells the VMM. None as long as there are no second versions: what is left
/// takes 2 to 10 CPU-s of a first login, and brings its next start 0.3 % at best. The tests have one all the same, or it would break unseen.
pub(crate) const WANTED: u32 =
    (better::IS_ON || cfg!(any(feature = "selftest", feature = "checks"))) as u32;

/// It has begun, and nobody else does its work from now on. If the VMM never starts it, the others do.
static THERE: AtomicBool = AtomicBool::new(false);
/// It sleeps until somebody [calls](call).
static SLEEPS: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_there() -> bool {
    THERE.load(Relaxed)
}

/// How many vCPUs run, with this one.
pub(crate) fn all() -> u32 {
    boot().cpus + boot().own_cpus
}

/// Whether this vCPU is the one.
pub(crate) fn is_it() -> bool {
    percpu::me().number >= boot().cpus
}

/// There is work, by what the caller has written before.
pub(crate) fn call() {
    if !is_there() {
        return;
    }
    // It says that it sleeps and then looks for work. Here it is the other way round, so one of the two sees the other.
    fence(SeqCst);
    if SLEEPS.load(Relaxed) && SLEEPS.swap(false, Relaxed) {
        apic::send(boot().cpus, apic::LOOK);
    }
}

/// There is what it works at. A self-test may want it without.
fn begins() -> bool {
    #[cfg(feature = "selftest")]
    if crate::selftest::beside::lets_own() {
        return true;
    }
    host::is_made()
}

/// All that this vCPU does. Interrupts are off, but for its sleep and the work.
pub(crate) fn run() -> ! {
    // The VMM has made one that nobody asked for. It isn't there for the others, and does only what the VMM asks of each vCPU.
    while WANTED == 0 {
        attend();
        sleep_until(0);
    }
    let look = boot().tsc_hz / LOOKS;
    while !begins() {
        attend();
        sleep_until(rdtsc() + look);
    }
    log::log!("monitor: what can wait has a vCPU of its own");
    THERE.store(true, SeqCst);
    let mut budget = Budget::new(rdtsc(), boot().tsc_hz);
    loop {
        attend();
        minute::look();
        let now = rdtsc();
        if !idle::has_work() {
            SLEEPS.store(true, Relaxed);
            // As in `call`.
            fence(SeqCst);
            if !idle::has_work() {
                let times = [idle::next_work(), minute::next()].into_iter();
                sleep_until(times.filter(|&time| time != 0).min().unwrap_or(0));
            }
            SLEEPS.store(false, Relaxed);
        } else if let Err(until) = budget.at(now) {
            sleep_until(until);
        } else if idle::go_on_own(budget.left()) {
            budget.use_up(rdtsc() - now);
        } else {
            sleep_until(now + look);
        }
    }
}

/// Does what an interrupt may have come for: it stops, if the VMM asks for that. Another one from here on ends the sleep.
fn attend() {
    percpu::me().way.take_noted();
    percpu::me().marks.set(0);
    // It never comes to `patience::rest`, which does that for the others.
    apart::pass();
    while let Some(park) = system::park() {
        host::park_own(park);
    }
}

/// Sleeps until an interrupt has come, as one does at this time. 0: at none. One that the work has let in counts.
fn sleep_until(time: u64) {
    if percpu::me().way.is_noted() {
        return;
    }
    if patience::Own.timer() != time {
        apic::deadline(time);
    }
    patience::Own.halt();
}
