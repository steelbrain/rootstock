//! A program comes to have something at a place near its code where it had nothing, while others run that code.
//!
//! A machine that does some instructions by other means may put code of its own there, within a branch's reach, and has to leave once
//! the program maps something, which takes no TLBI. Here all within reach of the code is mapped but for one hole of 32 MiB, and the hole goes
//! round: in each turn a vCPU makes the next one, now with a TLBI and now without, and fills the one before, as all others run code full of
//! instructions that not every CPU has. Then each vCPU looks whether it reads and runs at the filled place what is mapped there, and
//! whether the code still counts right, by both ASIDs that the program has.
//!
//! The entries are in a page that every vCPU has just written when a program begins, so who counts on hearing of the next write has
//! to see to that first. For some programs that page is alone in 2 MiB of memory, and for the others it is among tables. Some write
//! to it themselves, by either ASID. And in some the vCPU that fills the first hole has run nothing since it wrote there, so
//! its TLB may still know that it can.
use core::hint::spin_loop;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use super::{EFFORT, each_took, now};
use crate::cpu::{DONE, SVC, enter, user};
use crate::mmu::{
    Granule, MEMORY, NOT_GLOBAL, PXN, READ_ONLY, TABLE, Tables, USER, UXN, VALID, climb, fresh,
    reach, settle,
};
use crate::psci::cpu_off;

const CPUS: u64 = bare::RACERS as u64;
const PAGE: u64 = 1 << 14;
/// What an entry of level 2 is for. The program's are all in one table.
const PART: u64 = 1 << 25;
/// At the beginning of its part, whose other pages are all mapped.
const CODE: u64 = 0x4_0000_0000;
/// 128 bytes for each vCPU.
const DATA: u64 = 0x8_0000_0000;
/// Pages that every vCPU reads all the time.
const MANY: u64 = 0xc_0000_0000;
const READS: u64 = 256;
/// The parts that the code's branches reach, from its own.
const HOLES: [i64; 7] = [1, -4, 2, -3, 3, -2, -1];
/// A machine's own code may be in any of these pieces of a part.
const PIECE: u64 = 2 << 20;
/// Where a program has the page of its own entries.
const OWN: u64 = 0xe_0000_0000;
/// An entry for no address that is used, in the same 4 KiB as that of the first hole: a TLB may know no more at a time.
const SPARE: u64 = 0x5_0000_0000;

/// The turns of each program, and how many programs there are of the two kinds.
const TURNS: u64 = 2 * HOLES.len() as u64;
const ALONE: u64 = 12;
const AMONG: u64 = 24;
/// The tables of the second kind are used again after so many.
const AGAIN: u64 = 8;

/// The program's code: counts one by one in a loop, adds up without one, and reads.
const COUNTS: u64 = CODE;
const ADDS: u64 = CODE + 0x1000;
const LOADS: u64 = CODE + 0x2000;
/// Stores a word. In these 4 KiB are only instructions that every CPU has.
const STORES: u64 = CODE + 0x3000;
const ADDED: u64 = 64;
/// What is mapped at all other places: this at the beginning, and then code that gives a number, of two instructions wherever one begins.
const MARK: u64 = 0x1234_5678_9abc;
const NUMBER: u64 = 77;
const GIVES: u64 = 0xd401_ffe1_d280_09a0; // mov x0, #77; svc #DONE

/// The program's root, and its table of level 2.
static ROOT: AtomicU64 = AtomicU64::new(0);
static ENTRIES: AtomicU64 = AtomicU64::new(0);
static EMPTY: AtomicU64 = AtomicU64::new(0);
static FILLED: AtomicU64 = AtomicU64::new(0);
/// How many programs and turns have begun, and how often a vCPU has written to a program's table and has ended a turn.
static PROGRAMS: AtomicU64 = AtomicU64::new(0);
static TURN: AtomicU64 = AtomicU64::new(0);
static WRITTEN: AtomicU64 = AtomicU64::new(0);
static ENDED: AtomicU64 = AtomicU64::new(0);
/// How often a vCPU has run the code of a program whose first hole is filled by one that has not.
static RAN: AtomicU64 = AtomicU64::new(0);
static WRONG: AtomicU64 = AtomicU64::new(0);
/// How long the writes took that filled a hole.
static TOOK: AtomicU64 = AtomicU64::new(0);

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

fn write(at: u64, value: u64) {
    // SAFETY: a page of ours, by its physical address.
    unsafe { reach::<u64>(at).write_volatile(value) };
}

/// Copies code of EL0's into the page, and gives the address behind it.
fn copy(from: u64, to: u64) {
    const END: u32 = 0xd401_ffe1;
    for n in 0.. {
        // SAFETY: the code is there up to its last word.
        let word = unsafe { (from as *const u32).wrapping_add(n).read_volatile() };
        // SAFETY: a page of ours.
        unsafe { reach::<u32>(to).wrapping_add(n).write_volatile(word) };
        if word == END {
            break;
        }
    }
}

extern "C" fn main() {
    let (page, marked) = (fresh(1), fresh(1));
    let counts = el0_code!(
        "1: ldr x3, [x0]",
        "add x4, x3, #1",
        "casal x3, x4, [x0]",
        "subs x2, x2, #1",
        "b.ne 1b",
        "mov x0, x4"
    );
    let adds = el0_code!(
        "mov x1, #1",
        ".rept 64",
        "ldaddal x1, x3, [x0]",
        ".endr",
        "add x0, x3, #1"
    );
    let loads = el0_code!(
        "1: ldr x3, [x0]",
        "add x4, x4, x3",
        "add x0, x0, x1",
        "subs x2, x2, #1",
        "b.ne 1b",
        "mov x0, x4"
    );
    let stores = el0_code!("str x1, [x0]");
    for (from, to) in [
        (counts, COUNTS),
        (adds, ADDS),
        (loads, LOADS),
        (stores, STORES),
    ] {
        copy(from, page + (to - CODE));
    }
    write(marked, MARK);
    (16..PAGE)
        .step_by(8)
        .for_each(|at| write(marked + at, GIVES));
    for line in (0..PAGE).step_by(16) {
        maintain!("dc cvau", reach::<u8>(page + line) as u64);
        maintain!("dc cvau", reach::<u8>(marked + line) as u64);
    }
    maintain!("ic ialluis");

    let its = MEMORY | USER | NOT_GLOBAL | PXN | TABLE;
    let (code, data, filled) = (fresh(1), fresh(1), fresh(1));
    for at in (0..PAGE).step_by(8) {
        write(filled + at, marked | its | READ_ONLY);
        write(code + at, marked | its | READ_ONLY);
    }
    write(code, page | its | READ_ONLY);
    write(data, fresh(1) | its | UXN);
    FILLED.store(filled | VALID | TABLE, SeqCst);
    EMPTY.store(fresh(1), SeqCst);
    let new = |entries: u64| {
        let low = Tables::new(Granule::K16);
        low.set(0, 1, entries | VALID | TABLE);
        let own = fresh(1);
        write(own, entries | its | UXN);
        for (va, table) in [(CODE, code), (DATA, data), (MANY, filled), (OWN, own)] {
            write(entries + va / PART * 8, table | VALID | TABLE);
        }
        (low.root, entries)
    };
    let among: [_; AGAIN as usize] = core::array::from_fn(|_| new(fresh(1)));
    (1..CPUS).for_each(crate::psci::start);

    let kinds = [
        ("alone in 2 MiB", 0, ALONE),
        ("among others", ALONE, AMONG * EFFORT.load(SeqCst)),
    ];
    for (what, first, programs) in kinds {
        WRONG.store(0, SeqCst);
        TOOK.store(0, SeqCst);
        let since = now();
        for n in first..first + programs {
            // They go by the tables of the program before until then.
            wait(&ENDED, n * TURNS * CPUS);
            begin(if first == 0 {
                new(fresh(128) + 77 * PAGE)
            } else {
                among[(n % AGAIN) as usize]
            });
            program(0, n);
        }
        wait(&ENDED, (first + programs) * TURNS * CPUS);
        let turns = programs * TURNS;
        say!(
            "tables {what}: {} of {turns} turns went wrong",
            WRONG.load(SeqCst)
        );
        let took = TOOK.load(SeqCst) * 1_000_000 / turns * 1000 / read!("cntfrq_el0");
        let all = each_took(since, turns);
        say!("# {all} ns a turn, {took} of them to fill the hole");
    }
}

fn wait(count: &AtomicU64, until: u64) {
    while count.load(SeqCst) < until {
        spin_loop();
    }
}

fn entry(from_code: i64) -> u64 {
    ENTRIES.load(SeqCst) + (CODE / PART).wrapping_add_signed(from_code) * 8
}

/// Has all vCPUs go on with this program, whose tables none of them uses.
fn begin((root, entries): (u64, u64)) {
    ROOT.store(root, SeqCst);
    ENTRIES.store(entries, SeqCst);
    let filled = FILLED.load(SeqCst);
    write(entry(HOLES[0]), 0);
    HOLES[1..].iter().for_each(|&at| write(entry(at), filled));
    forget();
    PROGRAMS.fetch_add(1, SeqCst);
}

/// Drops what a TLB knows by the program's ASIDs.
fn forget() {
    maintain!("tlbi aside1is", 1 << 48);
    maintain!("tlbi aside1is", 2 << 48);
}

/// One vCPU's part in program `number`.
fn program(cpu: u64, number: u64) {
    let spare = ENTRIES.load(SeqCst) + SPARE / PART * 8 + 8 * cpu;
    let (has_not_run, by_itself) = (number % 2 != 0, number / 2 % 2 != 0);
    let put = |asid: u64, at: u64, value: u64| {
        if by_itself {
            return call(asid, STORES, [OWN + at % PAGE, value, 0]).is_some();
        }
        write(at, value);
        true
    };
    let mut good = put(1, spare, 0) && put(2, spare, 0);
    WRITTEN.fetch_add(1, SeqCst);
    wait(&WRITTEN, (number + 1) * CPUS);
    for turn in number * TURNS..(number + 1) * TURNS {
        let hole = |turn: u64| HOLES[(turn % TURNS) as usize % HOLES.len()];
        let asid = 1 + turn % 2;
        let is_first = has_not_run && turn == number * TURNS;
        if turn % CPUS == cpu {
            if is_first {
                wait(&RAN, (number / 2 + 1) * (CPUS - 1));
            } else {
                // All others are at it when the hole is filled.
                while ENDED.load(SeqCst) < turn * CPUS {
                    good &= works(cpu, turn);
                }
                good &= works(cpu, turn);
            }
            good &= put(asid, entry(hole(turn + 1)), 0);
            settle();
            if (turn / HOLES.len() as u64 + number) % 2 == 0 {
                forget();
            }
            let since = now();
            good &= put(asid, entry(hole(turn)), FILLED.load(SeqCst));
            TOOK.fetch_add(now() - since, SeqCst);
            settle();
            TURN.store(turn + 1, SeqCst);
        } else {
            if is_first {
                good &= works(cpu, turn);
                RAN.fetch_add(1, SeqCst);
            }
            while TURN.load(SeqCst) <= turn {
                good &= works(cpu, turn);
            }
        }
        // As it is for a CPU that takes an interrupt.
        settle();
        for asid in [1, 2] {
            good &= is_there(asid, hole(turn)) && works(cpu, asid);
        }
        good &= put(asid, spare, 0);
        if turn % TURNS == TURNS - 1 {
            set!("ttbr0_el1", EMPTY.load(SeqCst));
        }
        if !core::mem::replace(&mut good, true) {
            WRONG.fetch_add(1, SeqCst);
        }
        ENDED.fetch_add(1, SeqCst);
    }
}

/// Runs the program's code at `at` with this ASID, and gives x0. `None`: it has not come to its end.
fn call(asid: u64, at: u64, x: [u64; 3]) -> Option<u64> {
    set!("ttbr0_el1", ROOT.load(SeqCst) | asid << 48);
    let mut frame = user(at, x[0], x[1]);
    frame.x[2] = x[2];
    enter(&mut frame);
    if frame.class() == SVC && frame.esr & 0xffff == DONE {
        return Some(frame.x[0]);
    }
    say!(
        "# {at:#x} ended with ESR {:#x} at {:#x}, FAR {:#x}",
        frame.esr,
        frame.elr,
        frame.far
    );
    None
}

/// Whether the code counts right on this vCPU, and what is mapped elsewhere can be read.
fn works(cpu: u64, turn: u64) -> bool {
    let asid = 1 + turn % 2;
    let cell = DATA + 128 * cpu;
    let count = |rounds: u64| call(asid, COUNTS, [cell, 0, rounds]);
    let numbers = [count(1), call(asid, ADDS, [cell, 0, 0]), count(50)];
    let read = call(asid, LOADS, [MANY, PAGE, READS]);
    let Some(first) = numbers[0] else {
        return false;
    };
    numbers[1..] == [Some(first + ADDED), Some(first + ADDED + 50)] && read == Some(READS * MARK)
}

/// Whether each piece of the part at `from_code` can be read, and run.
fn is_there(asid: u64, from_code: i64) -> bool {
    let at = CODE.wrapping_add_signed(from_code * PART as i64);
    let pieces = PART / PIECE;
    let runs = |n: u64| call(asid, at + n * PIECE + 0x3000, [0; 3]) == Some(NUMBER);
    call(asid, LOADS, [at, PIECE, pieces]) == Some(pieces * MARK) && (0..pieces).all(runs)
}

/// The other vCPUs.
pub(crate) fn other(number: usize) -> ! {
    let programs = ALONE + AMONG * EFFORT.load(SeqCst);
    for n in 0..programs {
        wait(&PROGRAMS, n + 1);
        program(number as u64, n);
    }
    cpu_off()
}
