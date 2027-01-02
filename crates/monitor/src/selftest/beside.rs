//! Work that vCPUs do while they sleep ([`idle`]): they count what all write, each on from where the last one was stopped by an interrupt.
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};

use super::{meet, rounds};
use crate::percpu::{self, me};
use crate::{apic, idle, patience, start, system, x86};

type Each = [AtomicU64; abi::MAX_CPUS as usize];
/// How much each vCPU has written, and how much of it is counted: goes wrong if two do the work at a time.
static WRITTEN: Each = [const { AtomicU64::new(0) }; abi::MAX_CPUS as usize];
static COUNTED: Each = [const { AtomicU64::new(0) }; abi::MAX_CPUS as usize];
static HAS_WORK: AtomicBool = AtomicBool::new(false);
/// Whether the test has left some to do.
pub(crate) fn has_work() -> bool {
    HAS_WORK.load(Relaxed)
}

/// Does it. On the stack of [`idle`] alone.
pub(crate) fn work() {
    if !has_work() {
        return;
    }
    for (written, counted) in WRITTEN.iter().zip(&COUNTED) {
        for _ in counted.load(Relaxed)..written.load(Relaxed) {
            let before = counted.load(Relaxed);
            idle::breathe();
            counted.store(before + 1, Relaxed);
        }
    }
    HAS_WORK.store(false, Relaxed);
}

/// Nothing is lost or counted twice.
pub(super) fn beside(number: u32) {
    let cpus = start::boot().cpus;
    for round in 0..rounds(1000) {
        WRITTEN[number as usize].fetch_add(64, Relaxed);
        // At any place of the work. Shortly after it is asleep a vCPU does none.
        sleep(round * 7919 % 1_000_000);
        if round % 8 == 0 {
            system::wake(((number + 1) % cpus) as usize);
        }
    }
    meet();
    // On a full host nobody may have had the time yet: then they do it now.
    while (WRITTEN.iter().zip(&COUNTED)).any(|(written, counted)| {
        let [written, counted] = [written, counted].map(|of| of.load(Relaxed));
        assert!(counted <= written, "{counted} are counted of {written}");
        counted != written
    }) {
        sleep(1_000_000);
    }
    apic::deadline(0);
    x86::interrupts_for_a_moment();
    me().marks.set(0);
    meet();
}

/// For so long, or until another one's call comes. There is work meanwhile.
fn sleep(cycles: u64) {
    HAS_WORK.store(true, Relaxed);
    apic::deadline(x86::rdtsc() + cycles);
    let before = percpu::taken_all();
    let look = || {
        let come = percpu::taken_all() != before || me().marks.take() != 0;
        if come { Ok(()) } else { Err(me().timer.get()) }
    };
    patience::rest(look, || false);
}
