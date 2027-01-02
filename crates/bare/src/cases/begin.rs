//! What it takes to begin a program and to end it, for whom all that it needs is in memory: a space of its own with the
//! libraries that all share, their code and its own for the first time, pages that it has not touched yet, some of them written to, calls
//! of the kernel, and at the end a `TLBI` for each of the 34 ranges that it had: macOS sends 36 then,
//! of these sizes.
//!
//! First each of these for itself, by a kernel that does no more than it must, so what is left is mostly the machine's part. Then
//! all together, as it goes in a service or an app in its first 60 ms: most of the time is code, the kernel's and the
//! program's, that nobody ran for a while, flat over hundreds of places and once more or twice after that. Before each
//! program a vCPU reads what puts the last one's tables and code out of its nearer caches. One vCPU does so alone, and then all
//! four at once.
//!
//! As on every machine, a firmware has run before all that.
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

pub(crate) mod starts;

use crate::cases::common::{RET, write};
use crate::cases::{Samples, now};
use crate::cpu::{DONE, Frame, SVC, enter, user};
use crate::mmu::{
    Granule, MEMORY, NOT_GLOBAL, READ_ONLY, TABLE, Tables, USER, UXN, VALID, WIDE, climb, firmware,
    fresh, physical, reach, settle, use_low,
};

const CPUS: usize = 4;
/// The spaces that a vCPU takes in turns, each with an ASID of its own.
const SPACES: usize = 6;
const ROUNDS: usize = 60;
const WARM: usize = 2 * SPACES;

const PAGE: u64 = 1 << 14;
/// What a table of the last level is for.
const PART: u64 = 1 << 25;
const LOW: u64 = 0x10_0000_0000;
/// The code that all programs begin with and the list of what they do, in a table that all share.
const CODE_AT: u64 = LOW;
const LIST_AT: u64 = LOW + 8 * PAGE;
const NUMBERS_AT: u64 = LOW + 16 * PAGE;
/// The tables of a program's own data.
const DATA_AT: u64 = LOW + PART;
const DATA_PARTS: usize = 6;
/// The libraries: 2 GiB, whose tables all programs share.
const LIBRARIES_AT: u64 = LOW + 64 * PART;
const LIBRARIES: usize = 64;
const FUNCTIONS_IN: usize = 6;

const FUNCTIONS: usize = LIBRARIES * FUNCTIONS_IN;
/// And a page of the program's own code beside the data in each of its tables. So most of its `TLBI`s are for addresses near code.
const CALLED: usize = FUNCTIONS + DATA_PARTS;
const OWN_CODE: usize = 2000;
/// Pages of files, which are in memory. The first of them get written to later, so the program gets copies.
const FILES: usize = 128;
const COPIES: usize = 64;
/// Pages that begin with zeros.
const ZEROS: usize = 64;
const CALLS: usize = 192;

/// How often a program calls each function of a library as it goes, and how many functions of its own a kernel calls each time
/// that it is asked for something, for a begin and for an end.
const TIMES: usize = 3;
const KERNEL_FUNCTIONS: usize = 512;
const EACH_TIME: usize = 4;
const AT_ENDS: usize = 40;
/// Words of a function.
const WORDS: usize = 480;
/// And of one with sides that never run.
const WITH_SIDES: usize = 880;

/// What an address on the list is for, in its low bits.
const WRITE: u64 = 1;
const CALL: u64 = 2;
const KERNEL: u64 = 4;

/// Of each space: the root, the table below it, those of its data, and the pages that are its own. With 48 bits of address, the table
/// above that root is the last.
const SPACE_PAGES: u64 = (2 + DATA_PARTS + COPIES + ZEROS + WIDE as usize) as u64;
/// More than the second level of any CPU's caches has.
const OTHER_DATA: u64 = 8 << 20;

/// All read and execute, no ASID's.
const LIBRARY: u64 = MEMORY | USER | READ_ONLY | TABLE;
const OWN: u64 = MEMORY | USER | NOT_GLOBAL | UXN | TABLE;

/// Physical addresses: the tables that all share, programs' own code, the pages of files, all spaces, an empty root, and data that is nobody's.
struct Memory {
    common: AtomicU64,
    libraries: AtomicU64,
    code: AtomicU64,
    files: AtomicU64,
    spaces: AtomicU64,
    nothing: AtomicU64,
    other: AtomicU64,
    /// Functions of the kernel, a page each, and numbers that all functions read.
    kernel: AtomicU64,
    numbers: AtomicU64,
}
static MEMORY_AT: Memory = Memory {
    common: AtomicU64::new(0),
    libraries: AtomicU64::new(0),
    code: AtomicU64::new(0),
    files: AtomicU64::new(0),
    spaces: AtomicU64::new(0),
    nothing: AtomicU64::new(0),
    other: AtomicU64::new(0),
    kernel: AtomicU64::new(0),
    numbers: AtomicU64::new(0),
};
/// How long the list is of what a program does as it goes.
static LENGTH: AtomicU64 = AtomicU64::new(0);
/// Where the code that all begin with is.
static BEGIN: AtomicU64 = AtomicU64::new(0);
/// Whether the other vCPUs' programs go as they go, and whether they stop.
static GOES: AtomicU64 = AtomicU64::new(0);
static STOP: AtomicU64 = AtomicU64::new(0);
/// Whether functions are those that have sides that never run: one of these numbers.
static SIDES: AtomicU64 = AtomicU64::new(0);
const WITH: u64 = 1;
/// They are left out.
const WITHOUT: u64 = 2;

/// Does what the list from x0 to x1 says.
fn code() -> u64 {
    el0_code!(
        "4:",
        "cmp x0, x1",
        "b.eq 9f",
        "ldr x6, [x0], #8",
        "tbnz x6, #1, 6f",
        "tbnz x6, #2, 7f",
        "tbnz x6, #0, 5f",
        "ldr x7, [x6]",
        "add x4, x4, x7",
        "b 4b",
        "5:",
        "str x0, [x6, #7]",
        "b 4b",
        "6:",
        "sub x6, x6, #2",
        "blr x6",
        "b 4b",
        "7:",
        "svc #1",
        "b 4b",
        "9:"
    )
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

/// Where in its page function `n` begins: not all at one place.
const fn place_of(n: usize) -> u64 {
    (n * 37 % 800 * 16) as u64
}

/// A function that runs from its first word to its last, but for what it jumps over: a branch in seven instructions, one of 16
/// of them by a number that it has read. It reads numbers from x10 on, and changes x9, x11 and x12.
fn function(at: u64, random: &mut Random) {
    if SIDES.load(SeqCst) != 0 {
        return function_with_sides(at, random);
    }
    let mut words = [0; WORDS];
    for block in words.as_chunks_mut::<8>().0 {
        let r = random.next();
        let (number, bit, over) = (
            (r as u32 & 0x7ff) << 10,
            (r >> 11) as u32 & 31,
            (r >> 16) as u32 % 3,
        );
        let jump = match r >> 20 & 15 {
            0 => 0x3600_000b | bit << 19, // tbz w11, #bit
            1..6 => 0xb400_001f,          // cbz xzr
            _ => 0xb500_001f,             // cbnz xzr
        };
        *block = [
            0x8b0b_0129,            // add x9, x9, x11
            0xf940_014b | number,   // ldr x11, [x10, #number]
            0xca09_016c,            // eor x12, x11, x9
            jump | (over + 2) << 5, // over up to three
            0x9100_0529,            // add x9, x9, #1
            0xaa0c_0d29,            // orr x9, x9, x12, lsl #3
            0xd343_fd29,            // lsr x9, x9, #3
            0xcb0b_018c,            // sub x12, x12, x11
        ];
    }
    words[WORDS - 1] = RET;
    write_code(at, &words);
}

fn write_code(at: u64, words: &[u32]) {
    write(at, words);
    for line in (at..at + 4 * words.len() as u64 + 64).step_by(64) {
        maintain!("dc cvau", reach::<u8>(line) as u64);
    }
}

/// A function as compilers make them: half of its words never run. 19 words that do and a stretch that doesn't come by turns, of 4 to 40
/// words and 16 in the mean, as in an interpreter, a compiler and a database. The stretch is jumped over by a branch that always does, or
/// stands behind an end, and a branch that never does leads to it. Every other one ends with a jump to another page, as an error's way
/// does, and the rest go on with what runs.
///
/// Or the same without the words that never run.
fn function_with_sides(at: u64, random: &mut Random) {
    const RUNS: usize = 9;
    let mut words = [0; WITH_SIDES];
    let (mut to, mut left_out) = (0, 0);
    while to + left_out + 60 < WITH_SIDES {
        for _ in 0..2 {
            let r = random.next();
            let (number, bit) = ((r as u32 & 0x7ff) << 10, (r >> 11) as u32 & 31);
            let over = (r >> 16) as u32 % 3;
            let jump = match r >> 20 & 15 {
                0 => 0x3600_000b | bit << 19, // tbz w11, #bit
                1..3 => 0xb400_001f,          // cbz xzr
                _ => 0xb500_001f,             // cbnz xzr
            };
            let runs: [u32; RUNS] = [
                0x8b0b_0129,            // add x9, x9, x11
                0xf940_014b | number,   // ldr x11, [x10, #number]
                0xca09_016c,            // eor x12, x11, x9
                jump | (over + 2) << 5, // over up to three
                0x9100_0529,            // add x9, x9, #1
                0xaa0c_0d29,            // orr x9, x9, x12, lsl #3
                0xd343_fd29,            // lsr x9, x9, #3
                0xcb0b_018c,            // sub x12, x12, x11
                0x9100_0529,            // add x9, x9, #1
            ];
            words[to..to + RUNS].copy_from_slice(&runs);
            to += RUNS;
        }
        let r = random.next();
        let mut never = [4, 5, 6, 7, 7, 12, 40, 40][r as usize % 8];
        if SIDES.load(SeqCst) == WITHOUT {
            left_out += never;
            never = 0;
        }
        if r >> 8 & 1 == 0 {
            words[to] = 0xb400_001f | (never as u32 + 1) << 5; // cbz xzr, over it
        } else {
            words[to] = 0xb500_001f | 2 << 5; // cbnz xzr, to it
            to += 1;
            words[to] = 0x1400_0000 | (never as u32 + 1); // b, over it
        }
        to += 1;
        for (n, word) in words[to..to + never].iter_mut().enumerate() {
            *word = [0x8b0b_0129, 0xf940_014b, 0xaa0c_0d29][n % 3];
        }
        to += never;
        if r >> 9 & 1 == 0 && never != 0 {
            words[to - 1] = 0x1400_0000 | (PAGE / 4) as u32; // b, to the next page
        }
    }
    let words = &mut words[..WITH_SIDES - left_out];
    words[to..].fill(0xd503_201f); // nop
    if let Some(last) = words.last_mut() {
        *last = RET;
    }
    write_code(at, words);
}

/// A page of data, all over the program's tables.
const fn data_at(n: usize) -> u64 {
    let part = n % DATA_PARTS;
    DATA_AT + part as u64 * PART + ((n / DATA_PARTS) * 5 + part * 300) as u64 * PAGE
}

/// The page of a program's own code at one of its tables.
const fn own_code(part: usize) -> u64 {
    DATA_AT + part as u64 * PART + OWN_CODE as u64 * PAGE
}

fn put(table: u64, index: u64, entry: u64) {
    // SAFETY: an entry of a table of ours.
    unsafe { reach::<u64>(table + index * 8).write_volatile(entry) };
}

pub(crate) fn run() -> ! {
    // Whatever that leaves behind is there for as long as the machine runs.
    firmware();
    climb(Granule::K16, main)
}

extern "C" fn main() {
    make();
    let mut vcpu = Vcpu::new(0);
    vcpu.rounds([
        "a new space",
        "a function of a library for the first time",
        "a page of a file",
        "a page of zeros",
        "a copy of a page",
        "a call of the kernel",
        "the end",
        "all these",
    ]);
    vcpu.as_it_goes("as it goes");
    vcpu.goes_on("20 functions again after a TLBI for all libraries");
    // For four machines with a vCPU each at the same time: what they take more than one is the host's.
    if option_env!("BEGIN_ALONE").is_some() {
        return;
    }
    (1..CPUS as u64).for_each(crate::psci::start);
    vcpu.rounds([
        "4 at once: a new space",
        "4 at once: a function of a library for the first time",
        "4 at once: a page of a file",
        "4 at once: a page of zeros",
        "4 at once: a copy of a page",
        "4 at once: a call of the kernel",
        "4 at once: the end",
        "4 at once: all these",
    ]);
    GOES.store(1, SeqCst);
    vcpu.as_it_goes("4 at once: as it goes");
    STOP.store(1, SeqCst);
}

/// The same as it goes, with functions as compilers make them.
pub(crate) fn sides(with: bool) -> ! {
    SIDES.store(if with { WITH } else { WITHOUT }, SeqCst);
    climb(Granule::K16, sides_too)
}

extern "C" fn sides_too() {
    make();
    let name = match SIDES.load(SeqCst) {
        WITH => "as it goes, with sides that never run",
        _ => "as it goes, without the sides",
    };
    let mut vcpu = Vcpu::new(0);
    let mut samples = Samples::begin("the first time, as units are made or come from the file");
    let took = vcpu.goes();
    // One alone isn't told.
    // One alone is not told.
    samples.add(took, 1);
    samples.add(took, 1);
    samples.tell();
    vcpu.as_it_goes(name);
    // It goes on after the rest, so that somebody can look what it does.
    if crate::psci::rest() {
        for _ in 0..WARM {
            vcpu.goes();
        }
    }
}

pub(crate) fn other(cpu: usize) -> ! {
    let mut vcpu = Vcpu::new(cpu);
    while STOP.load(SeqCst) == 0 {
        if GOES.load(SeqCst) == 0 {
            vcpu.program();
        } else {
            vcpu.goes();
        }
    }
    crate::psci::off()
}

/// What all programs share.
fn make() {
    let tables = Tables::new(Granule::K16);
    let begin = physical(code() as *const u8);
    for page in 0..2 {
        let bits = MEMORY | USER | READ_ONLY;
        tables.map(
            CODE_AT + page * PAGE,
            3,
            (begin & !(PAGE - 1)) + page * PAGE,
            bits,
        );
    }
    BEGIN.store(CODE_AT + begin % PAGE, SeqCst);
    let (list, numbers) = (fresh(4), fresh(1));
    for page in 0..4 {
        let bits = MEMORY | USER | READ_ONLY | UXN;
        tables.map(LIST_AT + page * PAGE, 3, list + page * PAGE, bits);
    }
    tables.map(NUMBERS_AT, 3, numbers, MEMORY | USER | READ_ONLY | UXN);
    let mut random = Random(1);
    for n in 0..PAGE / 8 {
        put(numbers, n, random.next());
    }
    let kernel = fresh(KERNEL_FUNCTIONS as u64);
    for n in 0..KERNEL_FUNCTIONS as u64 {
        let frame = kernel + n * PAGE;
        function(frame + place_of(n as usize), &mut random);
    }
    MEMORY_AT.kernel.store(kernel, SeqCst);
    MEMORY_AT.numbers.store(numbers, SeqCst);
    // SAFETY: an entry of a table of ours.
    let common = unsafe { tables.place(LOW, 2).read_volatile() };
    MEMORY_AT.common.store(common, SeqCst);

    let libraries = fresh(LIBRARIES as u64);
    let mut next = 0;
    let mut add = |what: u64| {
        put(list, next, what);
        next += 1;
    };
    let text = fresh(CALLED as u64);
    MEMORY_AT.code.store(text + FUNCTIONS as u64 * PAGE, SeqCst);
    for n in 0..CALLED {
        let (library, page) = (n % LIBRARIES, n / LIBRARIES);
        let page = (page * 7 + library * 3) as u64;
        let frame = text + n as u64 * PAGE;
        let at = place_of(n);
        write(frame + at, &[0x9100_0529, RET]); // add x9, x9, #1
        function(frame + at + 8, &mut random);
        if n >= FUNCTIONS {
            add(own_code(n - FUNCTIONS) + at + CALL);
            continue;
        }
        put(libraries + library as u64 * PAGE, page, frame | LIBRARY);
        add(LIBRARIES_AT + library as u64 * PART + page * PAGE + at + CALL);
    }
    (0..FILES + ZEROS).for_each(|n| add(data_at(n)));
    (0..COPIES).for_each(|n| add(data_at(n) + WRITE));
    (0..CALLS).for_each(|_| add(KERNEL));
    // As it goes: the first call of a function comes among second and third ones of others, and what else there is in between.
    let what = |n: usize| {
        // SAFETY: what is on the list already.
        unsafe { reach::<u64>(list + n as u64 * 8).read_volatile() }
    };
    let others = PARTS.iter().sum::<usize>() - CALLED;
    let calls = CALLED * TIMES;
    let mut done = 0;
    for n in 0..calls {
        let first = n / TIMES;
        let called = if n % TIMES == 0 {
            first
        } else {
            random.next() as usize % (first + 1)
        };
        // The long function is behind the short one.
        add(what(called) + 8);
        while done * calls < others * (n + 1) {
            // A copy is of a page that the program has read, so these keep their order.
            add(what(CALLED + done));
            done += 1;
        }
    }
    LENGTH.store(next - PARTS.iter().sum::<usize>() as u64, SeqCst);
    settle();
    maintain!("ic ialluis");
    MEMORY_AT.libraries.store(libraries, SeqCst);
    MEMORY_AT.files.store(fresh(FILES as u64), SeqCst);
    let spaces = fresh(SPACE_PAGES * (CPUS * SPACES) as u64);
    MEMORY_AT.spaces.store(spaces, SeqCst);
    MEMORY_AT.nothing.store(fresh(1), SeqCst);
    MEMORY_AT.other.store(fresh(OTHER_DATA / PAGE), SeqCst);
}

struct Vcpu {
    cpu: usize,
    space: usize,
    /// Of so many.
    spaces: usize,
    random: Random,
}

/// The parts of a program's life on the list, and how many of each.
const PARTS: [usize; 5] = [CALLED, FILES, ZEROS, COPIES, CALLS];

impl Vcpu {
    fn new(cpu: usize) -> Vcpu {
        Vcpu::with_spaces(cpu, SPACES)
    }

    /// One that is a program in one after the other of so many spaces.
    fn with_spaces(cpu: usize, spaces: usize) -> Vcpu {
        // 16 bits of ASID, nothing in the low half, and PAN as every kernel has it that runs programs.
        set!("tcr_el1", read!("tcr_el1") | 1 << 36);
        use_low(MEMORY_AT.nothing.load(SeqCst));
        set!("sctlr_el1", read!("sctlr_el1") & !(1 << 23));
        // SAFETY: no access of the case's EL1 is by the low half.
        unsafe { core::arch::asm!(".inst 0xd500419f") }; // msr pan, #1
        let random = Random(cpu as u64 + 1);
        Vcpu {
            cpu,
            space: 0,
            spaces,
            random,
        }
    }

    /// Some programs, one after the other. Each part of their lives is told for itself.
    fn rounds(&mut self, names: [&'static str; 8]) {
        (0..WARM).for_each(|_| {
            self.program();
        });
        // What the CPU counts is of all these together, the last.
        let mut samples: [Samples; 8] = core::array::from_fn(|n| match names[n] {
            name if n == PARTS.len() + 2 => Samples::begin(name),
            name => Samples::beside(name),
        });
        for _ in 0..ROUNDS {
            let took = self.program();
            let times = [1].into_iter().chain(PARTS).chain([1, 1]);
            let all = took.iter().copied().chain([took.iter().sum()]);
            for ((samples, took), times) in samples.iter_mut().zip(all).zip(times) {
                samples.add(took, times as u64);
            }
        }
        samples.into_iter().rev().for_each(Samples::tell);
    }

    /// Some programs that go as they go.
    fn as_it_goes(&mut self, name: &'static str) {
        (0..WARM).for_each(|_| {
            self.goes();
        });
        let mut samples = Samples::begin(name);
        for _ in 0..ROUNDS {
            samples.add(self.goes(), 1);
        }
        samples.tell();
        // Its counts are to be taken from those before.
        let mut samples = Samples::begin("- the data read before each, in no time above");
        for _ in 0..ROUNDS {
            let since = now();
            self.next_space();
            samples.add(now() - since, 1);
        }
        samples.tell();
    }

    /// A program that goes on after a `TLBI` for its ASID and all the libraries, for which nothing has changed: a function in each of 20
    /// libraries, which it has called before. macOS does a hundred while an app is opened.
    fn goes_on(&mut self, name: &'static str) {
        let mut samples = Samples::begin(name);
        for _ in 0..ROUNDS / 10 {
            let space = self.next_space();
            space.make();
            space.run(0, CALLED, || ());
            for _ in 0..10 {
                let since = now();
                space.forget(LIBRARIES_AT, 3, 1);
                space.run(0, 20, || ());
                samples.add(now() - since, 1);
            }
            space.end();
        }
        samples.tell();
    }

    /// One program with all that its kernel does. The ticks that it took.
    fn goes(&mut self) -> u64 {
        let space = self.next_space();
        let since = now();
        self.kernel(AT_ENDS);
        space.make();
        let first = PARTS.iter().sum();
        space.run(first, LENGTH.load(SeqCst) as usize, || {
            self.kernel(EACH_TIME)
        });
        self.kernel(AT_ENDS);
        space.end();
        now() - since
    }

    /// The kernel calls some functions of its own.
    fn kernel(&mut self, count: usize) {
        let (kernel, numbers) = (&MEMORY_AT.kernel, &MEMORY_AT.numbers);
        let [kernel, numbers] = [kernel, numbers].map(|at| reach::<u8>(at.load(SeqCst)) as u64);
        for _ in 0..count {
            // Two of three times one of the first eighth.
            let r = self.random.next() as usize;
            let of = if r.is_multiple_of(3) {
                KERNEL_FUNCTIONS
            } else {
                KERNEL_FUNCTIONS / 8
            };
            let n = (r >> 8) % of;
            let at = kernel + n as u64 * PAGE + place_of(n);
            // SAFETY: a function that `function` made, which changes these registers alone.
            unsafe {
                core::arch::asm!("blr {at}", at = in(reg) at, in("x10") numbers, out("x9") _,
                    out("x11") _, out("x12") _, out("x30") _, options(nostack, readonly))
            };
        }
    }

    /// Reads other data, and gives the space whose turn it is.
    fn next_space(&mut self) -> Space {
        let other = MEMORY_AT.other.load(SeqCst);
        for at in (other..other + OTHER_DATA).step_by(64) {
            // SAFETY: memory of ours.
            unsafe { reach::<u64>(at).read_volatile() };
        }
        self.space = (self.space + 1) % self.spaces;
        let number = (self.cpu * self.spaces + self.space) as u64;
        Space {
            root: MEMORY_AT.spaces.load(SeqCst) + number * SPACE_PAGES * PAGE,
            asid: number + 1,
        }
    }

    /// One program from its begin to its end. The ticks of each part.
    fn program(&mut self) -> [u64; 7] {
        let space = self.next_space();
        let mut took = [0; 7];
        let mut since = now();
        let mut place = took.iter_mut();
        let mut lap = || {
            let until = now();
            if let Some(place) = place.next() {
                *place = until - since;
            }
            since = until;
        };
        space.make();
        lap();
        let mut first = 0;
        for count in PARTS {
            space.run(first, count, || ());
            first += count;
            lap();
        }
        space.end();
        lap();
        took
    }
}

/// A program's space, by the memory that it has for itself.
struct Space {
    root: u64,
    asid: u64,
}

impl Space {
    fn page(&self, n: usize) -> u64 {
        self.root + n as u64 * PAGE
    }

    /// Empty tables but for those that all share.
    fn make(&self) {
        let tables = 2 + DATA_PARTS;
        // SAFETY: tables of ours, which no vCPU uses any more.
        unsafe { reach::<u8>(self.root).write_bytes(0, tables * PAGE as usize) };
        let below = self.page(1);
        put(self.root, LOW >> 36, below | VALID | TABLE);
        put(below, 0, MEMORY_AT.common.load(SeqCst));
        for part in 0..DATA_PARTS {
            put(below, 1 + part as u64, self.page(2 + part) | VALID | TABLE);
            let code = MEMORY_AT.code.load(SeqCst) + part as u64 * PAGE;
            put(
                self.page(2 + part),
                OWN_CODE as u64,
                code | LIBRARY | NOT_GLOBAL,
            );
        }
        let libraries = MEMORY_AT.libraries.load(SeqCst);
        for part in 0..LIBRARIES as u64 {
            put(below, 64 + part, (libraries + part * PAGE) | VALID | TABLE);
        }
        let mut first = self.root;
        if WIDE {
            first = self.page(SPACE_PAGES as usize - 1);
            put(first, 0, self.root | VALID | TABLE);
        }
        settle();
        set!("ttbr0_el1", first | self.asid << 48);
    }

    /// Has the program do a part of the list, and is its kernel meanwhile, which does `more` each time.
    fn run(&self, first: usize, count: usize, mut more: impl FnMut()) {
        let at = LIST_AT + first as u64 * 8;
        let mut frame = user(BEGIN.load(SeqCst), at, at + count as u64 * 8);
        frame.x[10] = NUMBERS_AT;
        loop {
            enter(&mut frame);
            more();
            match (frame.class(), frame.esr & 0x3c) {
                (SVC, _) if frame.esr & 0xffff == DONE => return,
                (SVC, _) => {}
                (0x24, 0x04) => self.is_missing(&frame),
                (0x24, 0x0c) => self.is_written(&frame),
                _ => {
                    say!(
                        "a program stopped at {:#x}: {:#x}, {:#x}",
                        frame.elr,
                        frame.esr,
                        frame.far
                    );
                    crate::psci::off();
                }
            }
        }
    }

    /// The page of data that an address is on, the entry for it, by its table and place.
    fn entry(&self, va: u64) -> (usize, u64, u64) {
        let page = (va - DATA_AT) / PAGE;
        let (part, index) = ((page / 2048) as usize, page % 2048);
        let n = (index as usize - part * 300) / 5 * DATA_PARTS + part;
        (n, self.page(2 + part), index)
    }

    fn is_missing(&self, frame: &Frame) {
        let (n, table, index) = self.entry(frame.far);
        let entry = if n < FILES {
            (MEMORY_AT.files.load(SeqCst) + n as u64 * PAGE) | OWN | READ_ONLY
        } else {
            let page = self.page(2 + DATA_PARTS + COPIES + n - FILES);
            // SAFETY: a page of ours, which nobody has any more.
            unsafe { reach::<u8>(page).write_bytes(0, PAGE as usize) };
            page | OWN
        };
        put(table, index, entry);
        settle();
    }

    fn is_written(&self, frame: &Frame) {
        let (n, table, index) = self.entry(frame.far);
        let from = MEMORY_AT.files.load(SeqCst) + n as u64 * PAGE;
        let to = self.page(2 + DATA_PARTS + n);
        // SAFETY: two pages of ours, one of which nobody else has.
        unsafe { reach::<u8>(to).copy_from_nonoverlapping(reach::<u8>(from), PAGE as usize) };
        put(table, index, 0);
        maintain!("tlbi vale1is", self.asid << 48 | frame.far >> 12);
        put(table, index, to | OWN);
        settle();
    }

    /// All that the program had is forgotten, its own pages and the libraries' addresses, by a `TLBI` for each range that it had
    /// asked for, in the order of their addresses, as its last thread does it. Then the vCPU leaves the space, and one names its ASID alone.
    fn end(&self) {
        let range = |va, scale, count| self.forget(va, scale, count);
        for n in 0..DATA_PARTS as u64 {
            let first = DATA_AT + n * PART + n * 300 * PAGE;
            range(first, 1, 2);
            range(first + 128 * PAGE, 0, 16);
        }
        let library = |n: u64| LIBRARIES_AT + n * PART;
        range(library(0), 3, 1);
        range(library(32), 2, 8);
        range(library(40), 2, 3);
        range(library(43), 2, 3);
        (46..60).for_each(|n| range(library(n), 1, 16));
        (60..64).for_each(|n| range(library(n) + 3 * n * PAGE, 0, 24));
        set!("ttbr0_el1", MEMORY_AT.nothing.load(SeqCst));
        // The ASID is for the next program.
        maintain!("tlbi aside1is", self.asid << 48);
    }
    /// A `TLBI` for so many times 2, 64, 2,048 or 65,536 pages from an address on, by a `scale` of 0 to 3.
    fn forget(&self, va: u64, scale: u64, count: u64) {
        let range = self.asid << 48 | 2 << 46 | scale << 44 | (count - 1) << 39 | va >> 14;
        maintain!(".arch_extension tlb-rmi\ntlbi rvae1is", range);
    }
}
