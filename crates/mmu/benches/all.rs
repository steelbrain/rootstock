//! What a `TLBI` of all for one vCPU costs, and one of a page or of a range: `cargo bench -p mmu --bench all --profile dist`, a few
//! seconds.
//!
//! macOS 27's kernel does one at most switches between programs. The shape is that of one start with Safari opened three
//! times (2026-12-26): 606 x86 tables of the last level for the kernel and 161 blocks of 32 MiB, and 50 pages in each table. Two
//! programs take turns, with some 220 tables each, as while Safari opens (2026-12-28). From one switch to the next somebody writes
//! to a few pages of the kernel's tables, and always to the same ones of a program's.
//!
//! Between two switches other code runs for milliseconds, so little of what is looked at is still in the caches. The times are
//! with the third cache full of something else, and with everything at hand.
//!
//! What comes at one `TLBI` in many is timed by itself, for kernels of more tables: no interrupt reaches the vCPU meanwhile.
//!
//! Real x86 tables have to be told what goes: `INVLPG` and its like, which take some 100 ns each, aren't in these times.
use mmu::{Access, Filled, Hardware, Key, Op, Regime, Registers, Shadow, Shape, Tables};
use std::hint::black_box;
use std::sync::atomic::{
    AtomicBool, AtomicU64,
    Ordering::{Acquire, Relaxed, Release, SeqCst},
    fence,
};
use std::time::Instant;

/// ARM's pages.
const PAGE: u64 = 1 << 14;
/// What an ARM table of the last level is for, and an x86 one.
const PART: u64 = 1 << 25;
const LARGE: u64 = 1 << 21;
/// Room for so many bytes of ARM's tables, which lie next to each other or each in 2 MiB of its own.
const POOL: u64 = 64 << 20;
const MEMORY: u64 = 4 << 30;
/// The kernel's last tables, each with some of the 16 x86 ones that it stands for, and its blocks.
const KERNELS: u64 = 76;
const OF_KERNELS: u64 = 8;
const BLOCKS: u64 = 160;
/// The same of one program.
const PROGRAMS: u64 = 28;
const OF_PROGRAMS: u64 = 8;
/// Mapped pages in what an x86 table is for.
const PAGES: u64 = 50;
/// Pages of 4 KiB with tables that are written from one switch to the next, each for four x86 tables: the kernel's, each time
/// others, and always the same ones of a program.
const WRITTEN: usize = 3;
const OWN_WRITTEN: usize = 13;

const KERNEL: u64 = !0 << 47 | 10 << 36;
const PROGRAM: u64 = 1 << 36;
/// A page or, without bit 1, a block of normal memory that EL1 may write.
const LEAF: u64 = 1 << 10;
const TABLE: u64 = 3;
/// At one in so many `TLBI`s of all the monitor looks for more that is worth being kept.
const SETTLED: u32 = 32;
/// At one in so many rounds a page is written that was written in the last one too, and is let go.
const TWICE: usize = 8;
/// Rounds that are measured.
const AGAIN: usize = 640;
/// No interrupt is to wait for so many microseconds.
const DEAF: f64 = 200.0;
/// So many `TLBI`s in a row, each for another place.
const OPS: usize = 16;

struct Machine {
    words: Vec<AtomicU64>,
    /// ARM's tables, from address 0 on, each so far from the last one.
    arm: Vec<AtomicU64>,
    apart: u64,
    /// How many of their words were read, if they are counted.
    read: AtomicU64,
    /// The same of the x86 tables and what is about them.
    loaded: AtomicU64,
    is_counted: AtomicBool,
}

impl Machine {
    fn new(shape: &Shape, apart: u64) -> Machine {
        Machine {
            words: zeros(shape.words()),
            arm: zeros(POOL as usize / 8),
            apart,
            read: AtomicU64::new(0),
            loaded: AtomicU64::new(0),
            is_counted: AtomicBool::new(false),
        }
    }

    /// The word of a table.
    fn arm(&self, at: u64) -> Option<&AtomicU64> {
        self.words_of_arm(at, 1)?.first()
    }

    /// So many words of a table.
    fn words_of_arm(&self, at: u64, words: usize) -> Option<&[AtomicU64]> {
        let (table, rest) = (at / self.apart, at % self.apart);
        let first = ((table * PAGE + rest) / 8) as usize;
        self.arm.get(first..first + words).filter(|_| rest < PAGE)
    }
}

fn zeros(words: usize) -> Vec<AtomicU64> {
    (0..words).map(|_| AtomicU64::new(0)).collect()
}

impl Tables for Machine {
    fn read(&self, at: u64) -> Option<u64> {
        if self.is_counted.load(Relaxed) {
            self.read.fetch_add(1, Relaxed);
        }
        self.arm(at).map(|word| word.load(Acquire))
    }
    fn read_line(&self, at: u64) -> Option<[u64; 8]> {
        if self.is_counted.load(Relaxed) {
            self.read.fetch_add(8, Relaxed);
        }
        let line = self.words_of_arm(at, 8)?;
        Some(std::array::from_fn(|n| line[n].load(Acquire)))
    }
}

impl Hardware for Machine {
    fn load(&self, word: usize) -> u64 {
        if self.is_counted.load(Relaxed) {
            self.loaded.fetch_add(1, Relaxed);
        }
        self.words[word].load(Acquire)
    }
    fn store(&self, word: usize, value: u64) {
        self.words[word].store(value, Release);
    }
    fn clear(&self, word: usize, words: usize) {
        self.words[word..word + words]
            .iter()
            .for_each(|word| word.store(0, Release));
    }
    fn copy(&self, from: usize, to: usize, words: usize) {
        (0..words).for_each(|n| self.store(to + n, self.load(from + n)));
    }
    fn add(&self, word: usize, value: u64) -> u64 {
        self.words[word].fetch_add(value, SeqCst)
    }
    fn fence(&self) {
        fence(SeqCst);
    }
    fn frame(&self, word: usize) -> u64 {
        MEMORY + word as u64 * 8
    }
    fn forget(&self, _: u64) {}
    fn forget_space(&self) {}
    fn forget_all(&self) {}
    fn use_tables(&self, _: u64, _: u16, _: bool) {}
    fn use_for_users(&self, _: Option<(u64, u16)>) {}
    fn request(&self, _: u64) {}
    fn pause(&self) {}
    fn guest_physical(&self, pa: u64) -> u64 {
        pa
    }
    fn is_memory(&self, pa: u64) -> bool {
        pa < MEMORY
    }
    fn page(&self, at: u64) -> Option<usize> {
        (at < MEMORY).then_some((at >> 12) as usize)
    }
    fn address(&self, page: usize) -> u64 {
        (page as u64) << 12
    }
}

/// The same numbers each time.
struct Random(u64);

impl Random {
    fn below(&mut self, end: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % end
    }

    fn shuffle<T>(&mut self, all: &mut [T]) {
        for n in (1..all.len()).rev() {
            all.swap(n, self.below(n as u64 + 1) as usize);
        }
    }
}

/// ARM's tables while they are made.
struct Maker<'a> {
    machine: &'a Machine,
    random: Random,
    free: Vec<u64>,
}

impl Maker<'_> {
    fn table(&mut self) -> u64 {
        self.free
            .pop()
            .unwrap_or_else(|| fail("no room for a table"))
    }

    fn set(&self, table: u64, index: u64, entry: u64) {
        let Some(word) = self.machine.arm(table + index * 8) else {
            fail("no such table")
        };
        word.store(entry, Release);
    }

    /// Maps pages in the first `of` x86 tables of `parts` parts from `va` on, below the middle table `middle`. Where the
    /// pages are, and the last tables.
    fn map(&mut self, middle: u64, va: u64, parts: u64, of: u64) -> (Vec<u64>, Vec<u64>) {
        let (mut pages, mut tables) = (Vec::new(), Vec::new());
        for part in 0..parts {
            let table = self.table();
            self.set(middle, part, table | TABLE);
            tables.push(table);
            for n in 0..of {
                let mut places: Vec<u64> = (0..LARGE / PAGE).collect();
                self.random.shuffle(&mut places);
                for place in &places[..PAGES as usize] {
                    let index = n * (LARGE / PAGE) + place;
                    let mut to = POOL + self.random.below((MEMORY - POOL) / PAGE) * PAGE;
                    if self.machine.arm(to).is_some() {
                        to += PAGE;
                    }
                    self.set(table, index, to | LEAF | 3);
                    pages.push(va + part * PART + index * PAGE);
                }
            }
        }
        self.random.shuffle(&mut pages);
        (pages, tables)
    }
}

/// A vCPU, the program that it is in, and what is measured.
struct Case<'a> {
    machine: &'a Machine,
    shadow: Shadow,
    regimes: [(Regime, Key); 2],
    now: usize,
    /// Where the kernel reaches all tables.
    window: u64,
}

impl Case<'_> {
    fn fill(&mut self, va: u64, access: Access) {
        let regime = &self.regimes[self.now].0;
        let filled = self
            .shadow
            .fill(self.machine, regime, va, access, false, false);
        assert_eq!(filled, Ok(Filled::Mapped), "{va:#x}");
    }

    fn enter(&mut self, program: usize) {
        self.now = program;
        let (regime, key) = &self.regimes[program];
        let entered = self.shadow.enter(self.machine, regime, *key);
        assert_eq!(entered, Ok(()));
    }

    fn forget(&mut self) {
        let regime = &self.regimes[self.now].0;
        self.shadow.invalidate_here(self.machine, regime, Op::All);
    }

    /// The kernel writes what is there already to an entry of its tables, or of a program's.
    fn write(&mut self, at: u64) {
        self.fill(self.window + at, Access::Write);
        if let Some(word) = self.machine.arm(at) {
            word.store(word.load(Relaxed), Release);
        }
    }
}

fn fail(what: &str) -> ! {
    eprintln!("all: {what}");
    std::process::exit(1)
}

fn middle(mut all: Vec<f64>) -> [f64; 3] {
    all.sort_by(f64::total_cmp);
    [all[0], all[all.len() / 2], all[all.len() - 1]]
}

/// What a program has: how its tables are read, its pages, and its last tables.
type Program = ((Regime, Key), Vec<u64>, Vec<u64>);

/// A machine in which the kernel has so many last tables, each for so many x86 ones, and all is mapped: the pages of the kernel, its
/// last tables, and the two programs.
struct World<'a> {
    case: Case<'a>,
    random: Random,
    pages: Vec<u64>,
    tables: Vec<u64>,
    programs: [Program; 2],
}

fn shape() -> Shape {
    Shape {
        cpus: 1,
        frames: 7000,
        sets: 64,
        log: 1024,
        pages: (MEMORY >> 12) as usize,
        settled: SETTLED,
        slice: 1024,
    }
}

fn world(machine: &Machine, kernels: u64, of: u64) -> World<'_> {
    let mut random = Random(1);
    let count = (POOL / PAGE).min(MEMORY / machine.apart);
    let mut free: Vec<u64> = (1..count).map(|n| n * machine.apart).collect();
    random.shuffle(&mut free);
    let mut maker = Maker {
        machine,
        random,
        free,
    };

    let (root, middle_table) = (maker.table(), maker.table());
    maker.set(root, KERNEL >> 36 & 0x7ff, middle_table | TABLE);
    let (mut pages, tables) = maker.map(middle_table, KERNEL, kernels, of);
    let window = KERNEL + kernels * PART;
    // The first of these blocks are the kernel's window to all tables.
    for n in 0..BLOCKS {
        maker.set(middle_table, kernels + n, (n * PART) | LEAF | 1);
        pages.push(window + n * PART);
    }
    let programs = [1, 2].map(|asid| {
        let (low, middle_table) = (maker.table(), maker.table());
        maker.set(low, PROGRAM >> 36, middle_table | TABLE);
        let (pages, tables) = maker.map(middle_table, PROGRAM, PROGRAMS, OF_PROGRAMS);
        let registers = Registers {
            sctlr: 1,
            // 16 KiB pages and 47 bits in both halves, 40 bits of physical addresses, ASIDs of 16 bits.
            tcr: 17 | 17 << 16 | 2 << 14 | 1 << 30 | 2 << 32 | 1 << 36,
            ttbr0: asid << 48 | low,
            ttbr1: root,
            mair: 0xff,
            pa_bits: 40,
            wide: false,
        };
        let regime = Regime::new(&registers).unwrap_or_else(|_| fail("no such registers"));
        let key = Key {
            asid: asid as u16,
            table: low,
        };
        ((regime, key), pages, tables)
    });
    let random = maker.random;
    let mut case = Case {
        machine,
        shadow: Shadow::new(machine, shape(), 0, None),
        regimes: [programs[0].0, programs[1].0],
        now: 0,
        window,
    };
    for (n, (_, own, _)) in programs.iter().enumerate() {
        case.enter(n);
        own.iter().for_each(|&va| case.fill(va, Access::Read));
    }
    pages.iter().for_each(|&va| case.fill(va, Access::Read));

    World {
        case,
        random,
        pages,
        tables,
        programs,
    }
}

/// What takes long and comes seldom.
fn seldom(spoil: &impl Fn()) {
    println!(
        "\nLeast, middle and most in microseconds, and how many took over {DEAF}: the rounds of {SETTLED} that take longest, and the others.\n\
        One of the kernel's tables is written in two rounds in a row now and then, so that its page is let go and asked for again.\n\
        'x': last tables of the kernel, and x86 ones for each. 'apart': each of all tables lies in 2 MiB of its own. A block of the\n\
        kernel's in which one is written is told apart by pages of 4 KiB then: one x86 table more, and full.\n\
        In macOS (27 December) one TLBI in 52 took 5,000 to 12,400, and the others 15.6 in the middle"
    );
    for (kernels, of_kernels, apart) in [
        (KERNELS, OF_KERNELS, PAGE),
        (KERNELS, OF_KERNELS, LARGE),
        (300, OF_KERNELS, LARGE),
        (300, 14, LARGE),
        (300, 2, LARGE),
        (900, 2, LARGE),
    ] {
        let machine = Machine::new(&shape(), apart);
        let World {
            mut case,
            mut random,
            tables,
            ..
        } = world(&machine, kernels, of_kernels);
        let mut times = [Vec::new(), Vec::new()];
        let mut last: Vec<u64> = Vec::new();
        for round in 0..2 * AGAIN {
            // Now and then one of the last round's once more.
            let mut pages: Vec<u64> = Vec::new();
            pages.extend(last.first().filter(|_| round % TWICE == 0));
            while pages.len() < WRITTEN {
                // In the first half each of the tables has its turn.
                let any = random.below(tables.len() as u64) as usize;
                let turn = (round * WRITTEN + pages.len()) % tables.len();
                let table = tables[if round < AGAIN { turn } else { any }];
                let page = table + (random.below((of_kernels / 4).max(1)) << 12);
                if !last.contains(&page) && !pages.contains(&page) {
                    pages.push(page);
                }
            }
            pages.iter().for_each(|&page| case.write(page));
            last = pages;
            let next = 1 - case.now;
            for (n, times) in times.iter_mut().enumerate() {
                spoil();
                let start = Instant::now();
                if n == 0 {
                    case.enter(next);
                } else {
                    case.forget();
                }
                if round >= AGAIN {
                    times.push(start.elapsed().as_secs_f64() * 1e6);
                }
            }
        }
        let place = if apart == PAGE { "" } else { ", apart" };
        for (what, times) in ["enter", "TLBI"].iter().zip(times) {
            // One in so many looks for more to keep, always the same ones.
            let of = |first: usize| times.iter().skip(first).step_by(SETTLED as usize).copied();
            let longest = (0..SETTLED as usize)
                .max_by(|&a, &b| middle(of(a).collect())[1].total_cmp(&middle(of(b).collect())[1]))
                .unwrap_or_default();
            let others = (0..SETTLED as usize).filter(|&n| n != longest).flat_map(of);
            for (which, times) in [
                (format!("one in {SETTLED}"), of(longest).collect()),
                ("the others".to_string(), others.collect::<Vec<f64>>()),
            ] {
                let deaf = times.iter().filter(|&&time| time > DEAF).count();
                let [least, middle, most] = middle(times);
                let name = format!("{what}, {which}, {kernels} x {of_kernels}{place}");
                println!("{name:40}{least:9.1} {middle:6.1} {most:6.1} {deaf:5}");
            }
        }
    }
}

fn main() {
    let machine = Machine::new(&shape(), PAGE);
    let World {
        mut case,
        mut random,
        pages,
        tables,
        programs,
    } = world(&machine, KERNELS, OF_KERNELS);

    let others: Vec<AtomicU64> = zeros(48 << 20 >> 3);
    let spoil = || {
        let all = others.iter().step_by(8).map(|word| word.load(Relaxed));
        black_box(all.sum::<u64>());
    };
    println!(
        "Least, middle and most of 200 rounds in microseconds, and the words of ARM's tables that one reads"
    );
    println!(
        "{:34}{:>28}{:>34}",
        "", "to the other program", "TLBI of all"
    );
    for (what, kernels, own) in [
        ("nothing written", 0, 0),
        ("the kernel's written", WRITTEN, 0),
        ("the program's written", 0, OWN_WRITTEN),
        ("both written", WRITTEN, OWN_WRITTEN),
    ] {
        for is_cold in [true, false] {
            let mut times = [Vec::new(), Vec::new()];
            let (mut before, mut read) = (Vec::new(), [0; 2]);
            for round in 0..500 {
                let mut now = Vec::new();
                while now.len() < kernels {
                    // A 4 KiB page of those that a table has, and its first entry. One that is written twice in a row is let go.
                    let table = tables[random.below(tables.len() as u64) as usize];
                    let page = table + (random.below(OF_KERNELS / 4) << 12);
                    if !before.contains(&page) && !now.contains(&page) {
                        now.push(page);
                    }
                }
                now.iter().for_each(|&page| case.write(page));
                before = now;
                let next = 1 - case.now;
                for n in 0..own {
                    let table = programs[next].2[n / 2];
                    case.write(table + (n as u64 % 2) * 4096);
                }
                if is_cold {
                    spoil();
                }
                // The first are until pages are kept, or let go, and the last are counted.
                machine.is_counted.store(round >= 400, Relaxed);
                let mut last = machine.read.load(Relaxed);
                for (n, (times, read)) in times.iter_mut().zip(&mut read).enumerate() {
                    let start = Instant::now();
                    if n == 0 {
                        case.enter(next);
                    } else {
                        case.forget();
                    }
                    let time = start.elapsed();
                    if (200..400).contains(&round) {
                        times.push(time.as_secs_f64() * 1e6);
                    }
                    *read += machine.read.load(Relaxed) - last;
                    last = machine.read.load(Relaxed);
                }
                machine.is_counted.store(false, Relaxed);
            }
            let caches = if is_cold { "cold" } else { "at hand" };
            print!("{what:22}{caches:12}");
            for (times, read) in times.into_iter().zip(read) {
                let [least, middle, most] = middle(times);
                print!("{least:9.1} {middle:6.1} {most:6.1} {:5}", read / 100);
            }
            println!();
        }
    }

    machine.loaded.store(0, Relaxed);
    println!(
        "\nLeast, middle and most of 200 rounds in nanoseconds, for each of {OPS} with what they look at in no cache, and the words of x86 tables"
    );
    let own = programs[case.now].1.clone();
    for (what, all, len) in [
        ("a page of the kernel", &pages, PAGE),
        ("a page of the program", &own, PAGE),
        ("2 MiB of the kernel", &pages, LARGE),
        ("32 MiB of the program", &own, PART),
        ("256 MiB of the program", &own, 8 * PART),
    ] {
        let mut times = Vec::new();
        for round in 0..=200 {
            let mut of = || all[random.below(all.len() as u64) as usize];
            let ops: [u64; OPS] = core::array::from_fn(|_| of() & !(len.min(PART) - 1));
            all.iter().for_each(|&va| case.fill(va, Access::Read));
            spoil();
            // The last is counted.
            machine.is_counted.store(round == 200, Relaxed);
            let start = Instant::now();
            for va in ops {
                let asid = None;
                case.shadow
                    .invalidate(&machine, Op::Range { asid, va, len });
                case.shadow.finish(&machine, 0);
            }
            let took = start.elapsed();
            if round < 200 {
                times.push(took.as_secs_f64() * 1e9 / OPS as f64);
            }
            machine.is_counted.store(false, Relaxed);
        }
        let [least, middle, most] = middle(times);
        let loaded = machine.loaded.swap(0, Relaxed) as f64 / OPS as f64;
        println!("{what:34}{least:9.0} {middle:6.0} {most:6.0} {loaded:7.1}");
    }
    seldom(&spoil);
}
