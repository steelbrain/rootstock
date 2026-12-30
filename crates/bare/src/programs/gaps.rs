//! Code of several vCPUs, with nothing mapped near it.
//!
//! A machine that does some instructions by other means may put code of its own there, within a branch's reach. The first part
//! has 2,640 pages of 4 KiB that are full of such instructions, more than there may be room for: what was made for the first
//! ones goes, and is made anew, while others have theirs made. In the second part a vCPU writes to entries of page
//! tables that say that nothing is there, and they say the same afterwards. Whoever has something there has to leave, or to
//! see that it may stay.
//!
//! Each page mixes the addresses that it finds itself at, at both its ends, into its result, so to be taken for another one,
//! or to end in another one, shows.
use core::hint::spin_loop;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use super::EFFORT;
use crate::cpu::{DONE, SVC, enter, user};
use crate::mmu::{Granule, MEMORY, Tables, USER, climb, fresh, reach, use_low};
use crate::psci::cpu_off;

const CPUS: usize = bare::RACERS;
const PAGE: u64 = 1 << 14;
/// Each has its own copy, where copies are made.
const PART: u64 = 1 << 12;
/// At the beginning of what an entry of level 2 stands for.
const CODE: u64 = 0x10_0000_0000;
const PARTS: u64 = 2640;
const _: () = assert!(PARTS.is_multiple_of(CPUS as u64));
/// The program that calls them, the list of them, twice, and a page of data for each vCPU.
const CALLER: u64 = 0x20_0000_0000;
const LIST: u64 = CALLER + 64 * PAGE;
const LISTS: u64 = (2 * PARTS * 8).div_ceil(PAGE);
const DATA: u64 = LIST + 64 * PAGE;
/// How often all parts are called, each by one of the vCPUs, and by another the next time.
const ROUNDS: u64 = 10;
/// The parts of the second half, and how often the entries near them are written.
const FEW: u64 = 16;
const WRITES: u64 = 10_000;

/// `ldaddal x0, x4, [x1]`, which some CPUs lack.
const ADD: u32 = 0xf8e0_0024;
/// Before and behind the additions of a part. x0 is the result so far, and x1 the vCPU's data.
const FIRST: [u32; 3] = [
    0x1000_0005, // adr x5, .
    0xca05_0000, // eor x0, x0, x5
    0xa901_1020, // stp x0, x4, [x1, #16], which writes all 16 bytes at once on later CPUs
];
const LAST: [u32; 4] = [
    0x1000_0005, // adr x5, .
    0xca05_0000, // eor x0, x0, x5
    0x8b04_0c00, // add x0, x0, x4, lsl #3
    0xd65f_03c0, // ret
];
const ADDS: u64 = PART / 4 - (FIRST.len() + LAST.len()) as u64;
/// x0 is the place in the list, x1 the data, and x2 how many are to be called.
const CALLS: [u32; 8] = [
    0xaa00_03f4, // mov x20, x0
    0xaa02_03f5, // mov x21, x2
    0xaa1f_03e0, // mov x0, xzr
    0xf840_8688, // ldr x8, [x20], #8
    0xd63f_0100, // blr x8
    0xf100_06b5, // subs x21, x21, #1
    0x54ff_ffa1, // b.ne -3
    0xd401_ffe1, // svc #DONE
];
const _: () = assert!(DONE == 0xfff);

static LOW: AtomicU64 = AtomicU64::new(0);
/// The physical address of the data.
static NUMBERS: AtomicU64 = AtomicU64::new(0);
/// The part that runs, 1 or 2, and 3 at the end.
static NOW: AtomicU64 = AtomicU64::new(0);
/// vCPUs that are through with it.
static THROUGH: AtomicU64 = AtomicU64::new(0);
static IS_WRITTEN: AtomicU64 = AtomicU64::new(0);
static WRONG: AtomicU64 = AtomicU64::new(0);

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

fn write(at: u64, word: u32) {
    // SAFETY: a page of ours, which nothing runs yet.
    unsafe { reach::<u32>(at).write_volatile(word) };
}

extern "C" fn main() {
    let low = Tables::new(Granule::K16);
    let body = fresh(1);
    for part in 0..PAGE / PART {
        for word in 0..PART / 4 {
            let last = word.checked_sub(PART / 4 - LAST.len() as u64);
            let what = match (FIRST.get(word as usize), last) {
                (Some(&word), _) => word,
                (_, Some(n)) => LAST[n as usize],
                _ => ADD,
            };
            write(body + part * PART + word * 4, what);
        }
    }
    let caller = fresh(1);
    for (at, word) in (caller..).step_by(4).zip(CALLS) {
        write(at, word);
    }
    for page in [body, caller] {
        for line in (page..page + PAGE).step_by(16) {
            maintain!("dc cvau", reach::<u8>(line) as u64);
        }
    }
    maintain!("ic ialluis");
    for page in (0..PARTS * PART).step_by(PAGE as usize) {
        low.map(CODE + page, 3, body, MEMORY | USER);
    }
    low.map(CALLER, 3, caller, MEMORY | USER);
    let lists = fresh(LISTS);
    for n in 0..2 * PARTS {
        // SAFETY: as above. In no order.
        unsafe { reach::<u64>(lists + 8 * n).write_volatile(place(n)) };
    }
    for page in (0..LISTS * PAGE).step_by(PAGE as usize) {
        low.map(LIST + page, 3, lists + page, MEMORY | USER);
    }
    let data = fresh(CPUS as u64);
    for page in (0..CPUS as u64 * PAGE).step_by(PAGE as usize) {
        low.map(DATA + page, 3, data + page, MEMORY | USER);
    }
    NUMBERS.store(data, SeqCst);
    LOW.store(low.root, SeqCst);
    use_low(low.root);
    for cpu in 1..CPUS as u64 {
        crate::psci::start(cpu);
    }

    begin(1);
    much(0);
    end("more code than there may be room for");

    // What was made for it goes by itself, and so does what a machine has read of these entries.
    let near: [_; 8] = core::array::from_fn(|n| {
        let far = [-4, -3, -2, -1, 1, 2, 3, 4][n] * Granule::K16.entry(2) as i64;
        low.place(CODE.wrapping_add_signed(far), 2)
    });
    IS_WRITTEN.store(1, SeqCst);
    begin(2);
    for turn in 0..WRITES * EFFORT.load(SeqCst) {
        for entry in near {
            // SAFETY: an entry of a table of ours, which is 0 before and afterwards.
            unsafe { entry.write_volatile(0) };
        }
        (0..turn * 104_729 % 16_384).for_each(|_| spin_loop());
    }
    IS_WRITTEN.store(0, SeqCst);
    end("entries near it are written, and say what they said");
    NOW.store(3, SeqCst);
}

/// The part that the list has at `n`.
fn place(n: u64) -> u64 {
    CODE + n * 1009 % PARTS * PART
}

fn begin(part: u64) {
    WRONG.store(0, SeqCst);
    THROUGH.store(0, SeqCst);
    NOW.store(part, SeqCst);
}

/// Waits for the others, and tells.
fn end(what: &str) {
    while THROUGH.load(SeqCst) != CPUS as u64 - 1 {
        spin_loop();
    }
    say!("{what}: {} rounds went wrong", WRONG.load(SeqCst));
}

fn much(cpu: u64) {
    let share = PARTS / CPUS as u64;
    for round in 0..ROUNDS * EFFORT.load(SeqCst) {
        call(cpu, (cpu + round) % CPUS as u64 * share, share);
    }
}

/// Calls so many parts, from this one of the list on, and counts whether they gave something else than they should.
fn call(cpu: u64, first: u64, count: u64) {
    let data = reach::<u64>(NUMBERS.load(SeqCst) + cpu * PAGE);
    // SAFETY: this vCPU's own page.
    let mut number = unsafe { data.read_volatile() };
    let mut frame = user(CALLER, LIST + 8 * first, DATA + cpu * PAGE);
    frame.x[2] = count;
    enter(&mut frame);
    let mut result = 0_u64;
    for at in (first..first + count).map(place) {
        let add = result ^ at;
        let last = number.wrapping_add(add.wrapping_mul(ADDS - 1));
        number = last.wrapping_add(add);
        let end = at + PART - 4 * LAST.len() as u64;
        result = (add ^ end).wrapping_add(last << 3);
    }
    // SAFETY: as above.
    let is_number = unsafe { data.read_volatile() } == number;
    // SAFETY: as above. The next round begins with what is right.
    unsafe { data.write_volatile(number) };
    let has_ended = frame.class() == SVC && frame.esr & 0xffff == DONE;
    if !has_ended || !is_number || frame.x[0] != result {
        WRONG.fetch_add(1, SeqCst);
        say!(
            "# vCPU {cpu}: ESR {:#x}, at {:#x}, x0 {:#x}, not {result:#x}",
            frame.esr,
            frame.elr,
            frame.x[0]
        );
    }
}

/// The other vCPUs.
pub(crate) fn other(number: usize) -> ! {
    use_low(LOW.load(SeqCst));
    let cpu = number as u64;
    for part in 1..=2 {
        while NOW.load(SeqCst) < part {
            spin_loop();
        }
        if part == 1 {
            much(cpu);
        } else {
            let mut round = 0;
            while round == 0 || IS_WRITTEN.load(SeqCst) != 0 {
                call(cpu, round % 7, FEW);
                round += 1;
            }
        }
        THROUGH.fetch_add(1, SeqCst);
    }
    cpu_off()
}
