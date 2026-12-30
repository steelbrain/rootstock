//! A device whose answer takes the VMM 200 ms. One vCPU reads it again and again. Another does a `TLBI` with its `dsb` each millisecond, a third
//! takes a node off a list as often, and five sleep ten milliseconds at a time. Nobody changes a mapping of the device, so on a real chip the read
//! is no matter to any of the others: here it tells how long the slowest `dsb` took, and the slowest take, and how late the latest sleeper was.
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use crate::cases::common::{DATA, Line, together};
use crate::cases::now;
use crate::cases::slept::sleep;
use crate::gic::{self, VIRTUAL};
use crate::mmu::{Granule, climb, reach};
use crate::psci::cpu_off;

const CPUS: u64 = 8;
/// A register of the serial port that is none: `run-vm` has it answer late.
const LATE: u64 = bare::SERIAL + 0xf00;
const READS: u64 = 5;
/// What a `TLBI` for a page takes that nobody has: an ASID of nobody.
const NOWHERE: u64 = 0xf0 << 48 | DATA >> 12;
const PARTS: [&str; 3] = [
    "of a page that nobody has",
    "of everything",
    "of the device's page, which stays",
];

/// Which part it is, from 1 on.
static PART: Line = Line::new();
static DONE: Line = Line::new();
/// By part: the longest read, the longest `dsb` with its `TLBI`, how many of those, and the latest sleeper.
static MOST: [[AtomicU64; 4]; PARTS.len()] =
    [const { [const { AtomicU64::new(0) }; 4] }; PARTS.len()];
/// A list whose one node is behind itself, so that it is still there when it is taken.
static LIST: Line = Line::new();
/// The longest take, and how many.
static TAKEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Takes the first node off the list. Its `next` is read between the two of a pair, for which the monitor has all others keep out of the way.
fn take() {
    // SAFETY: loads and stores of a static of ours, and registers of its own.
    unsafe {
        asm!(
            "2: ldaxr {node}, [{list}]",
            "ldr {next}, [{node}]",
            "stlxr {failed:w}, {next}, [{list}]",
            "cbnz {failed:w}, 2b",
            list = in(reg) LIST.at(), node = out(reg) _, next = out(reg) _, failed = out(reg) _, options(nostack)
        );
    };
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    gic::start();
    LIST.set(LIST.at().expose_provenance() as u64);
    together(CPUS);
    let device = reach::<u32>(LATE);
    for (part, most) in (1..).zip(&MOST) {
        PART.set(part);
        for _ in 0..READS {
            let since = now();
            // SAFETY: reads a register of a device, which does nothing else.
            unsafe { device.read_volatile() };
            most[0].fetch_max(now() - since, SeqCst);
        }
    }
    PART.set(PARTS.len() as u64 + 1);
    DONE.wait_for(|done| done == CPUS - 1);
    let hz = read!("cntfrq_el0");
    for (name, most) in PARTS.iter().zip(&MOST) {
        let [read, wait, times, late] = most.each_ref().map(|its| its.load(SeqCst));
        let [read, wait, late] = [read, wait, late].map(|ticks| ticks * 1000 / (hz / 1000));
        say!(
            "a TLBI {name}: {wait} us at most, of {times}; a sleeper {late} us late at most; a read of the device {read} us"
        );
    }
    let [longest, times] = TAKEN.each_ref().map(|its| its.load(SeqCst));
    say!(
        "a node off a list: {} us at most, of {times}; it takes a pair of exclusives with a load in between",
        longest * 1000 / (hz / 1000)
    );
}

pub(crate) fn other(number: usize) -> ! {
    let hz = read!("cntfrq_el0");
    if number > 2 {
        gic::join();
        gic::mark(gic::ENABLE, VIRTUAL);
    }
    let device = reach::<u32>(LATE).addr() as u64;
    loop {
        // What begins in one part counts for that.
        let part = PART.get() as usize;
        if part > PARTS.len() {
            break;
        }
        let Some(most) = part.checked_sub(1).map(|part| &MOST[part]) else {
            continue;
        };
        let since = now();
        if number > 2 {
            sleep(10);
            most[3].fetch_max((now() - since).saturating_sub(hz / 100), SeqCst);
            continue;
        }
        if number == 2 {
            take();
            TAKEN[0].fetch_max(now() - since, SeqCst);
            TAKEN[1].fetch_add(1, SeqCst);
            wait_until(since + hz / 1000);
            continue;
        }
        match part {
            1 => maintain!("tlbi vae1is", NOWHERE),
            2 => maintain!("tlbi vmalle1is"),
            _ => maintain!("tlbi vaae1is", device << 8 >> 20),
        }
        most[1].fetch_max(now() - since, SeqCst);
        most[2].fetch_add(1, SeqCst);
        wait_until(since + hz / 1000);
    }
    DONE.add(1);
    cpu_off()
}

fn wait_until(end: u64) {
    while now() < end {
        core::hint::spin_loop();
    }
}
