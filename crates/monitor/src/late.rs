//! What a halted vCPU saw late: an ARM timer whose time had come, or a call of another vCPU. Only with the feature
//! `counts`.
//!
//! A lost interrupt shows here by its time, as the vCPU sleeps on until another one comes. So does a host that has no
//! CPU for the vCPU, and KVM tells how long that was ("steal time"), so both stand side by side. Right before each halt
//! two things are checked that must hold then, or the vCPU could sleep for too long: see [`WRONG`].
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use crate::percpu::me;
use crate::x86::rdtsc;
use crate::{apic, log, patience, quiet, start};

/// What a vCPU is woken for.
#[derive(Clone, Copy)]
enum What {
    Timer,
    Call,
    /// A call whose interrupt had not come when something else ended the halt.
    Unheard,
    /// The same for a device's line.
    Line,
    /// An interrupt that the interrupt controller had before the halt.
    Waited,
}

const NAMES: [&str; 5] = [
    "a timer",
    "a call",
    "a call without its interrupt",
    "a device's line without its interrupt",
    "an interrupt from before the halt",
];

/// What was wrong before a halt: the interrupt controller had an interrupt for the vCPU and nobody called it, even by
/// the end of the halt (who sends one puts it there first, and calls next); or the CPU's timer wasn't set to the
/// deadline of ARM's.
const WRONG: [&str; 2] = [
    "an interrupt waited of which nobody told",
    "the timer was not set",
];

/// How often, how long together and at most, and for how much of that the host had no CPU for the vCPU, which KVM tells
/// in ns. The others are in cycles.
struct Sum {
    times: AtomicU64,
    all: AtomicU64,
    most: AtomicU64,
    host: AtomicU64,
}

static LATE: [Sum; NAMES.len()] = [const {
    Sum {
        times: AtomicU64::new(0),
        all: AtomicU64::new(0),
        most: AtomicU64::new(0),
        host: AtomicU64::new(0),
    }
}; NAMES.len()];
static BEFORE: [AtomicU64; WRONG.len()] = [const { AtomicU64::new(0) }; WRONG.len()];
static HALTS: AtomicU64 = AtomicU64::new(0);

/// Of each vCPU, when the first call came that it has not attended to, or 0.
static CALLED: [AtomicU64; abi::MAX_CPUS as usize] =
    [const { AtomicU64::new(0) }; abi::MAX_CPUS as usize];
/// Whether an interrupt waited when the vCPU last found nothing to do.
static WAITS: [AtomicBool; abi::MAX_CPUS as usize] =
    [const { AtomicBool::new(false) }; abi::MAX_CPUS as usize];
/// When a line was first seen to have risen without an interrupt, or 0. Only the vCPU that gets these writes it.
static RISEN: AtomicU64 = AtomicU64::new(0);

fn own() -> &'static AtomicU64 {
    &CALLED[me().number as usize]
}

/// Those of `cpus`, a bit each by number, are about to be called.
pub(crate) fn calls(cpus: u64) {
    let now = rdtsc();
    for (cpu, called) in CALLED.iter().enumerate() {
        if cpus >> cpu & 1 != 0 && called.load(Relaxed) == 0 {
            called.store(now, Relaxed);
        }
    }
}

/// This vCPU is about to look for what it was called for.
pub(crate) fn heard() {
    own().store(0, Relaxed);
}

/// The vCPU has found nothing to do. An interrupt `waits` all the same, or not.
pub(crate) fn check(waits: bool) {
    WAITS[me().number as usize].store(waits, Relaxed);
}

/// One that has come meanwhile is no longer due, and its interrupt waits.
fn is_ahead(deadline: u64) -> bool {
    deadline == 0 || rdtsc() < deadline
}

/// Runs `halt`, which is to end at `deadline` at the latest if that is not 0, and notes what came before its end.
pub(crate) fn halted(deadline: u64, halt: impl FnOnce()) {
    let set = apic::set_to();
    if is_ahead(deadline) {
        BEFORE[1].fetch_add((set != deadline).into(), Relaxed);
    }
    let waits = WAITS[me().number as usize].swap(false, Relaxed);
    let (from, stolen) = (rdtsc(), patience::stolen());
    quiet::halts(from);
    halt();
    let (to, stolen) = (rdtsc(), patience::stolen() - stolen);
    let marked = |vector: u8| me().marks.get() >> (vector - 0xe0) & 1 != 0;
    let wakers = [apic::TIMER, abi::VECTOR, apic::LOOK, apic::REQUEST];
    let by = wakers.iter().position(|&vector| marked(vector));
    quiet::halted(from, to, by.unwrap_or(wakers.len()));
    HALTS.fetch_add(1, Relaxed);
    let note = |what: What, since: u64| {
        let late = to.saturating_sub(since.max(from));
        if since != 0 && late > start::boot().tsc_hz / 1000 {
            let sum = &LATE[what as usize];
            sum.times.fetch_add(1, Relaxed);
            sum.all.fetch_add(late, Relaxed);
            sum.most.fetch_max(late, Relaxed);
            sum.host.fetch_add(stolen, Relaxed);
        }
    };
    note(What::Timer, deadline);
    let called = own().load(Relaxed);
    let call = if marked(apic::LOOK) {
        What::Call
    } else {
        What::Unheard
    };
    note(call, called);
    if waits {
        note(What::Waited, from);
        BEFORE[0].fetch_add((called == 0).into(), Relaxed);
    }
    let shared = log::shared();
    if me().number == shared.irq_cpu.load(Relaxed) {
        let risen = shared.raised.iter().any(|word| word.load(Relaxed) != 0);
        if !risen || marked(abi::VECTOR) {
            RISEN.store(0, Relaxed);
        } else if RISEN.load(Relaxed) == 0 {
            RISEN.store(to, Relaxed);
        } else {
            note(What::Line, RISEN.load(Relaxed));
        }
    }
}

pub(crate) fn tell() {
    let us = (start::boot().tsc_hz / 1_000_000).max(1);
    log::log!("counts: late: {} halts", HALTS.load(Relaxed));
    for (sum, name) in LATE.iter().zip(NAMES) {
        let [times, all, most, host] =
            [&sum.times, &sum.all, &sum.most, &sum.host].map(|sum| sum.load(Relaxed));
        if times != 0 {
            log::log!(
                "counts: late: {name} was seen over 1 ms late {times} times, by {} us together and {} at most; the host had no CPU for {} us of these halts",
                all / us,
                most / us,
                host / 1000
            );
        }
    }
    for (times, name) in BEFORE.iter().zip(WRONG) {
        let times = times.load(Relaxed);
        if times != 0 {
            log::log!("counts: late: before {times} halts {name}");
        }
    }
}
