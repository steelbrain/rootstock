//! What a page costs that a vCPU had before and has to find again: programs that take turns, each with some hundred pages of
//! its own and of libraries that all share.
//!
//! Nothing here faults on a real chip. A machine that keeps tables of its own fills them again when their room went to
//! another program, when more `TLBI`s came meanwhile than it keeps, when a `TLBI` named pages that are as they were, and
//! when the program was on another vCPU before. The parts are these causes, and the last line has them as often as they were
//! counted while macOS opened programs. As counted there is also which pages of a table a program touches: of four side by
//! side 1.8, of eight 2.3, of 32 3.5 and of the 128 in 2 MiB 5, nearly all to read.
//!
//! The `TLBI`s meanwhile name a page that nobody has. A monitor that knows which pages it has given to somebody passes them by, as ours does,
//! so these parts don't say what it costs to look through those that a program has missed: the case `missed` does.
//!
//! One page of ten counts. Before it, a program reads as much as puts the machine's own tables and code out of the CPU's
//! nearer caches, as they are by the time that a real program's next page is missing. Each visit goes over the pages twice:
//! `NAME, again` is the same page when it is there.
use core::ops::Range;
use core::sync::atomic::{AtomicI64, AtomicU64, Ordering::SeqCst};

use crate::cases::{Samples, now};
use crate::cpu::{enter, user};
use crate::mmu::{
    Granule, MEMORY, NOT_GLOBAL, PXN, READ_ONLY, TABLE, Tables, USER, UXN, VALID, climb, fresh,
    reach, use_low,
};
use crate::psci::{cpu_off, off};

const CPUS: usize = 4;
/// The most programs that take turns.
const PROGRAMS: usize = 230;
/// So many are at home on a vCPU.
const FEW: usize = 48;

const PAGE: u64 = 1 << 14;
/// What a table of the last level is for, and its entries.
const PART: u64 = 1 << 25;
const ENTRIES: usize = 2048;
/// Parts whose tables all programs share, and those that each has for itself.
const SHARED: usize = 6;
const PARTS: usize = 8;
/// The 2 MiB of a part that have pages for a program, of 16.
const PIECES: usize = 6;
/// The most pages of a program.
const PAGES: usize = 512;

const LOW: u64 = 0x10_0000_0000;
/// Another table that all share: the code, which is global, the list of pages, and pages to begin with.
const COMMON: u64 = part_at(PARTS);
const LIST: u64 = COMMON + PAGE;
const FIRST: u64 = COMMON + 2 * PAGE;
/// A page there that nobody has, and an ASID of nobody.
const NOWHERE: u64 = COMMON + 100 * PAGE;
const NOBODY: u64 = 0xfff0;
const LINES: u64 = part_at(PARTS + 1);

/// One of so many pages counts, and one of so many visits.
const EACH: u64 = 10;
const MEASURED: usize = 20;
/// How many lines a program reads before a page that counts: as many as make a fault as dear as it was in macOS, whose programs
/// do much between two of them.
const BETWEEN: u64 = 40_000;

const fn part_at(part: usize) -> u64 {
    LOW + part as u64 * PART
}

struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// The roots of the programs, and what the numbers on a program's pages add up to.
static ROOTS: [AtomicU64; PROGRAMS] = [const { AtomicU64::new(0) }; PROGRAMS];
static COUNT: AtomicU64 = AtomicU64::new(0);
static SUM: AtomicU64 = AtomicU64::new(0);
/// What a missing page cost by now, each cause as often as it was counted: thousandths of a picosecond.
static MIX: AtomicI64 = AtomicI64::new(0);

/// Reads the pages on the list from x0 to x1, writes to those whose address is odd, and adds up their numbers in x4. Page x16
/// from here and each x17th behind it is one that counts: before it x3 lines are read from x2 on, which x5 chooses, x15 has the
/// ticks that these pages took, and x19 how many they were.
fn code() -> u64 {
    el0_code!(
        "5:",
        "ldr x6, [x0], #8",
        "subs x16, x16, #1",
        "b.eq 7f",
        "tbz x6, #0, 6f",
        "sub x6, x6, #1",
        "str x0, [x6, #64]",
        "6:",
        "ldr x7, [x6]",
        "add x4, x4, x7",
        "cmp x0, x1",
        "b.lo 5b",
        "b 9f",
        "7:",
        "mov x16, x17",
        "mov x8, x3",
        "8:",
        "madd x5, x5, x9, x10",
        "ubfx x11, x5, #40, #19",
        "lsl x11, x11, #6",
        "ldr x12, [x2, x11]",
        "subs x8, x8, #1",
        "b.ne 8b",
        "mrs x13, cntvct_el0",
        "tbz x6, #0, 6f",
        "sub x6, x6, #1",
        "str x0, [x6, #64]",
        "6:",
        "ldr x7, [x6]",
        "mrs x14, cntvct_el0",
        "add x4, x4, x7",
        "sub x14, x14, x13",
        "add x15, x15, x14",
        "add x19, x19, #1",
        "cmp x0, x1",
        "b.lo 5b",
        "9:"
    )
}

/// Which entries of a part's table a program touches.
fn touched(part: usize, turns: &mut [usize; 3]) -> [bool; ENTRIES] {
    let mut touched = [false; ENTRIES];
    for n in 0..PIECES {
        let piece = (n * 5 + part) % 16;
        for a in 0..1 + n % 2 {
            let first = piece * 128 + (n + a) % 4 * 32;
            turns[0] += 1;
            for b in 0..1 + turns[0] % 2 {
                let first = first + (turns[0] + b) % 4 * 8;
                turns[1] += 1;
                for c in 0..if turns[1].is_multiple_of(4) { 2 } else { 1 } {
                    let first = first + (turns[1] + c) % 2 * 4;
                    turns[2] += 1;
                    let count = [1, 2, 1, 3, 1, 2, 1, 1, 3, 1, 2, 1, 4, 1, 2, 3][turns[2] % 16];
                    for d in 0..count {
                        touched[first + (turns[2] / 16 + d) % 4] = true;
                    }
                }
            }
        }
    }
    touched
}

/// Makes the programs, all with pages at the same addresses.
fn make() {
    // The largest first, as each lies at a multiple of its size.
    let lines = fresh(PART / PAGE);
    let frames = fresh(ENTRIES as u64);
    for n in 0..ENTRIES as u64 {
        // SAFETY: the pages just taken.
        unsafe { reach::<u64>(frames + n * PAGE).write_volatile(n + 1) };
    }
    let list = fresh(1);
    let put = |table: u64, at: usize, entry: u64| {
        // SAFETY: a page of ours, which nothing uses yet.
        unsafe { reach::<u64>(table + at as u64 * 8).write_volatile(entry) };
    };
    let mut random = Random(0x2545_f491_4f6c_dd1d);
    let (mut turns, mut count, mut sum) = ([0; 3], 0, 0);
    let mut pages = [0; PAGES];
    let own = [0; PARTS - SHARED].map(|_| fresh(1));
    let common: [u64; SHARED] = [0; SHARED].map(|_| fresh(1));
    for part in 0..PARTS {
        let touched = touched(part, &mut turns);
        let is_shared = part < SHARED;
        let bits =
            MEMORY | USER | NOT_GLOBAL | TABLE | PXN | UXN | if is_shared { READ_ONLY } else { 0 };
        let table = if is_shared {
            common[part]
        } else {
            own[part - SHARED]
        };
        for (n, &touched) in touched.iter().enumerate() {
            let frame = ((n * 5 + part * 331) % ENTRIES) as u64;
            // One of six is not there, if the program doesn't need it.
            let is_there = touched || !random.next().is_multiple_of(6);
            if is_there {
                put(table, n, (frames + frame * PAGE) | bits);
            }
            if touched {
                let is_written = !is_shared && random.next().is_multiple_of(6);
                pages[count] = part_at(part) + n as u64 * PAGE + u64::from(is_written);
                sum += frame + 1;
                count += 1;
            }
        }
    }
    for n in (1..count).rev() {
        pages.swap(n, (random.next() % (n as u64 + 1)) as usize);
    }
    for (n, page) in pages[..count].iter().enumerate() {
        put(list, n, *page);
    }
    for n in 0..4 {
        put(list, PAGES + n, FIRST + n as u64 * PAGE + n as u64 % 2);
    }
    let bits = MEMORY | USER | NOT_GLOBAL;
    let every = fresh(1);
    let code_page = fresh(1);
    // SAFETY: the code lies in this file, and is not as long as that.
    unsafe { reach::<u8>(code_page).copy_from_nonoverlapping(code() as *const u8, 256) };
    maintain!("ic ialluis");
    put(
        every,
        0,
        code_page | MEMORY | USER | READ_ONLY | PXN | TABLE,
    );
    // Global, so that a `TLBI` for an address near it may concern every program.
    put(
        every,
        1,
        list | bits & !NOT_GLOBAL | READ_ONLY | PXN | UXN | TABLE,
    );
    for n in 0..4 {
        put(
            every,
            2 + n,
            (frames + n as u64 * PAGE) | bits | PXN | UXN | TABLE,
        );
    }
    for root in &ROOTS {
        let program = Tables::new(Granule::K16);
        for part in 0..PARTS {
            let table = if part < SHARED {
                common[part]
            } else {
                let table = fresh(1);
                // SAFETY: two tables of ours.
                unsafe {
                    reach::<u8>(table)
                        .copy_from_nonoverlapping(reach(own[part - SHARED]), PAGE as usize);
                };
                table
            };
            program.set(part_at(part), 2, table | VALID | TABLE);
        }
        program.set(COMMON, 2, every | VALID | TABLE);
        program.map(LINES, 2, lines, bits | READ_ONLY | PXN | UXN);
        root.store(program.root, SeqCst);
    }
    COUNT.store(count as u64, SeqCst);
    SUM.store(sum, SeqCst);
}

/// What going over pages gave: the sum of their numbers, and of those that count the ticks and how many they were.
struct Seen {
    sum: u64,
    ticks: u64,
    count: u64,
}

/// Goes over a part of the list. `from`: the first page that counts, or none.
fn over(first: usize, count: u64, from: Option<u64>, seed: &mut u64) -> Seen {
    let at = LIST + first as u64 * 8;
    let mut frame = user(COMMON, at, at + count * 8);
    (frame.x[2], frame.x[3], frame.x[5]) = (LINES, between(), *seed);
    (frame.x[9], frame.x[10]) = (0x5851_f42d_4c95_7f2d, 0x1405_7b7e_f767_814f);
    (frame.x[16], frame.x[17]) = (from.unwrap_or(0), EACH);
    enter(&mut frame);
    *seed = frame.x[5];
    Seen {
        sum: frame.x[4],
        ticks: frame.x[15],
        count: frame.x[19],
    }
}

fn between() -> u64 {
    option_env!("FILL_BETWEEN").map_or(BETWEEN, |n| n.parse().unwrap_or(BETWEEN))
}

/// What visits took: to come to the program, and its pages, gone over the first time and again.
struct Visits {
    coming: Samples,
    first: Samples,
    again: Samples,
}

/// The names of a part's three times.
macro_rules! part {
    ($name:literal) => {
        [
            concat!($name, ": to come to it"),
            $name,
            concat!($name, ", again"),
        ]
    };
}

impl Visits {
    fn begin([coming, first, again]: [&'static str; 3]) -> Visits {
        Visits {
            coming: Samples::begin(coming),
            first: Samples::begin(first),
            again: Samples::begin(again),
        }
    }

    /// Gives how much longer a page took the first time, in picoseconds.
    fn tell(self) -> i64 {
        let all = [self.first, self.again, self.coming];
        let [first, again, _] = all.map(|samples| samples.tell_middle() as i64);
        first - again
    }
}

struct Vcpu {
    seed: u64,
}

impl Vcpu {
    /// Goes to a program, and has it run its code on some pages that are not measured.
    fn go(&mut self, program: usize) {
        let root = ROOTS[program].load(SeqCst);
        set!("ttbr0_el1", root | (program as u64 + 1) << 48);
        over(PAGES, 4, None, &mut self.seed);
    }

    /// Goes to a program and over its pages, and once more if that is measured.
    fn visit(&mut self, program: usize, visits: Option<&mut Visits>) {
        let (count, sum) = (COUNT.load(SeqCst), SUM.load(SeqCst));
        let Some(visits) = visits else {
            self.go(program);
            over(0, count, None, &mut self.seed);
            return;
        };
        // The one before reads as much as before each page that counts.
        over(PAGES, 1, Some(1), &mut self.seed);
        let since = now();
        self.go(program);
        let took = now() - since;
        visits.coming.add(took, 1);
        say!("coming {program}: {} ns", took * 1_000_000 / (read!("cntfrq_el0") / 1000));
        let from = 1 + self.seed % EACH;
        for samples in [&mut visits.first, &mut visits.again] {
            let seen = over(0, count, Some(from), &mut self.seed);
            assert!(seen.sum == sum, "the pages have other numbers");
            samples.add(seen.ticks, seen.count);
        }
    }

    /// So many programs, one after the other, and after each visit so many `TLBI`s for a page that nobody has.
    fn round(&mut self, programs: Range<usize>, tlbis: u64, mut visits: Option<&mut Visits>) {
        let each = programs.len() / MEASURED;
        for (n, program) in programs.enumerate() {
            let is_measured = n % each.max(1) == 0;
            self.visit(program, visits.as_deref_mut().filter(|_| is_measured));
            for _ in 0..tlbis {
                maintain!("tlbi vae1is", NOBODY << 48 | NOWHERE >> 12);
            }
        }
    }

    /// Programs that were here before, but come back only after a `TLBI` for all their pages, which are as they were.
    fn told(&mut self, visits: &mut Visits) {
        for program in 0..MEASURED {
            self.visit(program, None);
            for part in 0..PARTS {
                let range = (program as u64 + 1) << 48 | 2 << 46 | 2 << 44 | part_at(part) >> 14;
                maintain!(".arch_extension tlb-rmi\ntlbi rvae1is", range);
            }
            self.visit(program, Some(visits));
        }
    }
}

/// How many programs take turns, how many `TLBI`s come between two of them, and what the parts are called.
const ROUNDS: [(usize, u64, [&str; 3]); 5] = [
    (FEW, 0, part!("48 programs")),
    (72, 0, part!("72 programs")),
    (150, 0, part!("150 programs")),
    (FEW, 2, part!("96 TLBIs meanwhile")),
    (FEW, 8, part!("384 TLBIs meanwhile")),
];

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    set_up();
    make();
    say!("{} pages each", COUNT.load(SeqCst));
    let mut vcpu = Vcpu { seed: 1 };
    let only = option_env!("FILL_ONLY").is_some();
    let prices = ROUNDS.map(|(programs, tlbis, names)| {
        if only && (programs, tlbis) != (150, 0) {
            return 0;
        }
        vcpu.round(0..programs, tlbis, None);
        let mut visits = Visits::begin(names);
        vcpu.round(0..programs, tlbis, Some(&mut visits));
        visits.tell()
    });
    if only {
        return;
    }
    let mut visits = Visits::begin(part!("a TLBI for all its pages"));
    vcpu.told(&mut visits);
    let told = visits.tell();
    MIX.store(prices[2] * 404 + prices[4] * 212 + told * 133, SeqCst);
    leave_to(1);
}

/// The next vCPU goes on, alone: this one switches itself off, as it may have the same CPU.
fn leave_to(cpu: usize) -> ! {
    crate::psci::start(cpu as u64);
    cpu_off()
}

/// 16 bits of ASID, and nothing in the low half.
fn set_up() {
    // Programs may read the virtual counter.
    set!("cntkctl_el1", 1 << 1);
    set!("tcr_el1", read!("tcr_el1") | 1 << 36);
    use_low(read!("ttbr0_el1") & 0xffff_ffff_f000);
}

/// The others come to the programs for the first time.
pub(crate) fn other(cpu: usize) -> ! {
    set_up();
    let mut vcpu = Vcpu { seed: cpu as u64 };
    // Its memory for tables has been used before the first that is measured comes.
    vcpu.round(150..PROGRAMS, 0, None);
    let mut visits = Visits::begin(part!("on another vCPU before"));
    vcpu.round(0..MEASURED, 0, Some(&mut visits));
    MIX.fetch_add(visits.tell() * 251 / (CPUS as i64 - 1), SeqCst);
    vcpu.round(150..PROGRAMS, 0, None);
    let mut visits = Visits::begin(part!("on this vCPU too"));
    vcpu.round(0..MEASURED, 0, Some(&mut visits));
    visits.tell();
    if cpu + 1 < CPUS {
        leave_to(cpu + 1);
    }
    say!(
        "a page that is missing, by how often each was: {} ns",
        MIX.load(SeqCst) / 1_000_000
    );
    off()
}
