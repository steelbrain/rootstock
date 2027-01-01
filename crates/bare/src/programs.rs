//! The programs, one to a file.
mod again;
mod allocator;
mod code;
mod devices;
mod endings;
mod evicted;
mod exceptions;
mod exclusives;
mod floating;
mod gaps;
mod halves;
mod handoff;
mod hot;
mod interrupts;
mod keys;
mod kicked;
mod messages;
mod order;
mod overtaken;
mod paging;
mod pieces;
mod pointers;
mod points;
mod psci;
mod recode;
mod regions;
mod registers;
mod remap;
mod rests;
mod signed;
mod steps;
mod straddle;
mod tables;
mod threads;
mod timers;
mod wakes;
mod whole;
mod wide;

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};

use bare::{CASES, PROGRAMS};

use crate::mmu::Granule;
use crate::start::Started;

/// The program that runs.
pub(crate) static RUNNING: AtomicUsize = AtomicUsize::new(0);
/// How many times as much as usual the programs do that look for races.
pub(crate) static EFFORT: AtomicU64 = AtomicU64::new(1);

/// The virtual counter.
fn now() -> u64 {
    read!("cntvct_el0")
}

/// How long each of `times` took since then, in nanoseconds.
fn each_took(since: u64, times: u64) -> u64 {
    (now() - since) * 1000 / times * 1_000_000 / read!("cntfrq_el0")
}

/// Runs a program on the first vCPU.
pub(crate) fn run(number: usize, name: &str) {
    RUNNING.store(number, SeqCst);
    match name {
        "exceptions" => exceptions::run(),
        "again" => again::run(),
        "again-smp" => again::run_with_another(),
        "registers" => registers::run(),
        "psci" => psci::run(),
        "exclusives" => exclusives::run(),
        "code" => code::run(),
        "devices" => devices::run(),
        _ if name.starts_with("order") => order::run(),
        "remap" => remap::run(),
        "overtaken" => overtaken::run(),
        "recode" => recode::run(),
        "regions" => regions::run(),
        "endings" => endings::run(),
        "straddle-16k" => straddle::run(Granule::K16),
        "straddle-4k" => straddle::run(Granule::K4),
        "timers" => timers::run(),
        "interrupts" => interrupts::one(),
        "interrupts-smp" => interrupts::several(),
        "wakes" => wakes::run(),
        "whole" => whole::run(),
        "keys" => keys::run(),
        "messages" => messages::run(),
        "pieces" => pieces::run(),
        "gaps" => gaps::run(),
        "evicted" => evicted::run(),
        "wide" => wide::run(),
        "handoff" => handoff::run(),
        "kicked" => kicked::run(),
        "rests" => rests::run(),
        "threads" => threads::run(),
        "floating" => floating::run(),
        "hot" => hot::run(),
        "allocator" => allocator::run(),
        "signed" => signed::run(),
        "steps" => steps::run(),
        "halves" => halves::run(),
        "points" => points::run(),
        "tables" => tables::run(),
        "pointers" => pointers::run(),
        "paging-16k" => paging::run(Granule::K16),
        "paging-4k" => paging::run(Granule::K4),
        _ => say!("{name} is listed and not there"),
    }
}

/// What the other vCPUs do once started.
pub(crate) fn other(number: usize, started: &Started) -> ! {
    let program = RUNNING.load(SeqCst);
    if let Some(case) = program.checked_sub(PROGRAMS.len()) {
        crate::cases::other(number, CASES[case].name);
    }
    match PROGRAMS[program].name {
        "psci" => psci::other(number, started),
        "exclusives" => exclusives::other(number),
        "code" => code::other(number),
        name if name.starts_with("order") => order::other(number),
        "remap" => remap::other(number),
        "overtaken" => overtaken::other(),
        "recode" => recode::other(number),
        "regions" => regions::other(number),
        "hot" => hot::other(number),
        "allocator" => allocator::other(number),
        "endings" => endings::other(number),
        "straddle-16k" | "straddle-4k" => straddle::other(number),
        "interrupts-smp" => interrupts::other(number),
        "wakes" => wakes::other(),
        "handoff" => handoff::other(number),
        "messages" => messages::other(number),
        "kicked" => kicked::other(number),
        "rests" => rests::other(),
        "threads" => threads::other(number),
        "pointers" => pointers::other(),
        "points" => points::other(),
        "keys" => keys::other(),
        "gaps" => gaps::other(number),
        "evicted" => evicted::other(number),
        "wide" => wide::other(),
        "again-smp" => again::other(),
        name => {
            say!("{name} has nothing to do for vCPU {number}");
            crate::psci::off()
        }
    }
}
