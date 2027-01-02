//! What the cache costs with as much code in it as a start of macOS translates: `cargo timed -p cache
//! --bench cache`, some ten seconds. `-- full`: only with a store that stays full, `-- kept`: only the units on
//! their way to the file, `-- ranges`: only a program's end,
//! `-- libraries`: only a program's start beside others, `-- begins`: only a large program's start on eight vCPUs,
//! `-- ahead`: only room that is made ahead of need, `-- moves`: only a program that begins again at another address,
//! `-- wakes`: only [programs that begin with the pages of others](wakes),
//! `-- ages`: only [half an hour with little memory](ages), `-- holds`: only [how long the lock is held](holds) as room gets scarce.
//!
//! 500,000 units of 40 instructions in 10,000 pages: a third of them the kernel's, a third Apple's
//! shared region, both global, and a third in 100 programs' spaces, which use the same addresses. Each vCPU has to find
//! a page before it goes there, as in the monitor.
//! Each operation is timed in short rounds, by 1, 4 and 8 threads at once that do nothing else. What
//! is printed is the time one thread waits for one operation: in the fastest round, and in the
//! median one. The fastest is the one to compare, as a busy machine takes the CPU away in others.
//! The units, pages and addresses asked for are spread evenly, so nearly all of them are cold.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ops::RangeInclusive;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use cache::store::{Act, File, Identity, Kept, PageDigest, Room, Sink};
use cache::{
    Addresses, Area, Asked, Cache, ExitId, Found, Gates, Image, Key, LINE, Level, Lines, Look,
    MARKS, Mapping, MarkSet, Moment, PAGE, PlaceError, Said, Table, Waits, Walks,
};
use unit::{
    Ctx, EntryPoint, Exit, FlagsAt, Home, HostFlags, JMP, MapId, RegisterMap, Reloc, Row, SpaceId,
    Stub, Unit, Words,
};

#[path = "cache/ages.rs"]
mod ages;
#[path = "cache/holds.rs"]
mod holds;
#[path = "cache/wakes.rs"]
mod wakes;

const PAGES: usize = 10_000;
const KERNEL_PAGES: usize = 3_500;
const GLOBAL_PAGES: usize = 7_000;
const SPACE_PAGES: usize = 30;
const SPACES: usize = (PAGES - GLOBAL_PAGES) / SPACE_PAGES;
const UNITS_IN_PAGE: usize = 50;
const UNITS: usize = PAGES * UNITS_IN_PAGE;
/// Placed by one thread before the rounds that time `place` add the rest.
const FILL: usize = UNITS - PLACE_ROUNDS * PLACE_OPS * (1 + 4 + 8);
const PLACE_ROUNDS: usize = 25;
const PLACE_OPS: usize = 400;
const WORDS: usize = 40;
const CODE: usize = 240;
/// A page's words. The cache does not look into them.
static COPY: [u32; 4096] = [0; 4096];
const EXIT_STUB: usize = 17;
const THREADS: [usize; 3] = [1, 4, 8];
/// Where macOS has its libraries.
const LIBRARIES: u64 = 0x1_8000_0000;
/// The same, where one more thread does something else.
const BESIDE: [usize; 3] = [1, 3, 7];
/// One more than the threads: it stays in translated code when it is told to.
const VCPUS: usize = 9;
const TABLE_ENTRIES: u32 = 4096;
/// Of the second table behind each of EL0's.
const SECOND_ENTRIES: u32 = 1 << 18;

/// Counts what is allocated while it is told to.
struct Counting;

static COUNT: AtomicBool = AtomicBool::new(false);
static BYTES: AtomicUsize = AtomicUsize::new(0);
static BLOCKS: AtomicUsize = AtomicUsize::new(0);

fn counted(blocks: usize, bytes: usize) {
    if COUNT.load(Ordering::Relaxed) {
        BLOCKS.fetch_add(blocks, Ordering::Relaxed);
        BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
}

// SAFETY: the system's allocator does the work, with what it is given here. A block that grows is
// copied, as the monitor cannot move pages under it the way an operating system does.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        counted(1, layout.size());
        // SAFETY: the caller's word.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        counted(1, layout.size());
        // SAFETY: the caller's word.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        counted(1_usize.wrapping_neg(), layout.size().wrapping_neg());
        // SAFETY: the caller's word.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn fail(what: &str) -> ! {
    eprintln!("cache bench: {what}");
    std::process::exit(1)
}

/// Spreads `n` over all of `u64`.
fn mix(n: usize) -> usize {
    let n = (n as u64).wrapping_add(0x9e37_79b9_7f4a_7c15);
    let n = (n ^ n >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let n = (n ^ n >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
    (n ^ n >> 31) as usize
}

/// Where every program has its own code.
const PROGRAM: u64 = 0x1_0000_0000;

fn key(page: usize) -> Key {
    let (ctx, va) = if page < KERNEL_PAGES {
        (Ctx::EL1, 0xffff_fe00_0700_0000 + page as u64 * PAGE)
    } else if page < GLOBAL_PAGES {
        (Ctx(0), 0x1_8000_0000 + page as u64 * PAGE)
    } else {
        let page = (page - GLOBAL_PAGES) % SPACE_PAGES;
        (Ctx(0), PROGRAM + page as u64 * PAGE)
    };
    Key {
        frame: frame(page),
        va_page: va,
        ctx,
    }
}

/// The program that has a page, if only one does.
fn space_of(page: usize) -> Option<usize> {
    Some(page.checked_sub(GLOBAL_PAGES)? / SPACE_PAGES)
}

/// What the tables of a program lead to: all but the pages of others.
fn look(space: usize) -> impl Fn(&mut [Asked]) {
    move |pages| {
        for page in pages {
            let n = page.key.va_page.wrapping_sub(PROGRAM) / PAGE;
            page.found = if n < SPACE_PAGES as u64 {
                let own = frame(GLOBAL_PAGES + space * SPACE_PAGES + n as usize);
                (page.key.frame == own).then_some(Mapping::PAGE)
            } else {
                Some(Mapping {
                    global: page.key.ctx.has(Ctx::EL1),
                    ..Mapping::PAGE
                })
            };
        }
    }
}

/// Neighbours in a program are not neighbours in memory.
fn frame(page: usize) -> u64 {
    0x8_0000_0000 + (page * 7919 % PAGES) as u64 * PAGE
}

/// A unit's page and its first word.
fn position(unit: usize) -> (usize, u32) {
    let (page, index) = (unit / UNITS_IN_PAGE, unit % UNITS_IN_PAGE);
    (page, (index * 80) as u32)
}

fn pc(unit: usize) -> u64 {
    let (page, word) = position(unit);
    key(page).va_page + u64::from(word) * 4
}

/// Units come in no order of their addresses.
fn nth(n: usize) -> usize {
    n * 314_159 % UNITS
}

/// Where a unit's two exits go: to the next unit of its page, and to a function that many call.
fn targets(unit: usize) -> [usize; 2] {
    let page = unit / UNITS_IN_PAGE;
    let next = page * UNITS_IN_PAGE + (unit + 1) % UNITS_IN_PAGE;
    // One of 1000 by the cube of a random number: a tenth of the calls go to the first of them.
    let random = (mix(unit) % 1000) as f64 / 1000.0;
    let popular = (random.powi(3) * 1000.0) as usize * 97;
    let called = if page < KERNEL_PAGES {
        popular
    } else {
        KERNEL_PAGES * UNITS_IN_PAGE + popular
    };
    [next, called]
}

fn template() -> Unit {
    let mut code = vec![0x90; CODE];
    code[CODE - 5] = JMP;
    code[CODE - 13] = JMP;
    let flags = [
        FlagsAt::Saved,
        FlagsAt::Borrow,
        FlagsAt::Logic,
        FlagsAt::SavedAnd(HostFlags(3)),
    ];
    let row = |n: usize| Row {
        host: (n * 6) as u32,
        word: n as u32,
        len: 1,
        flags: flags[mix(n) % 4],
        map: MapId((n % 5) as u16),
        commit: (n % 5) as u16,
        enter: n % 5 != 0,
    };
    // Loops have others of the registers at hand.
    let map = |n: usize| {
        let at = |of: usize| {
            if of < 14 || of == 14 + n {
                Home::Reg(of as u8)
            } else {
                Home::Slot
            }
        };
        RegisterMap {
            x: core::array::from_fn(at),
            v: core::array::from_fn(at),
            made: Vec::new(),
        }
    };
    Unit {
        code,
        used: core::iter::once(0..WORDS as u32).collect(),
        entries: vec![EntryPoint { word: 0, host: 0 }],
        side: (0..WORDS).map(row).collect(),
        maps: (0..4).map(map).collect(),
        exits: [CODE - 13, CODE - 5]
            .map(|host| Exit {
                host: host as u32,
                target: 0,
                stays: false,
            })
            .into(),
        relocs: vec![
            Reloc::GuestPc { at: 16, add: 8 },
            Reloc::Stub {
                at: 40,
                id: Stub::Lookup,
            },
            Reloc::Known { at: 60, id: 0 },
        ],
        is_region: false,
        low: Vec::new(),
    }
}

/// The template as this unit.
fn become_unit(template: &mut Unit, unit: usize) {
    let (page, word) = position(unit);
    let moved = word.wrapping_sub(template.used[0].start);
    template.used[0] = word..word + WORDS as u32;
    template.entries[0].word = word;
    for row in &mut template.side {
        row.word = row.word.wrapping_add(moved);
    }
    for (exit, target) in template.exits.iter_mut().zip(targets(unit)) {
        exit.target = pc(target).wrapping_sub(key(page).va_page).cast_signed();
    }
}

struct At(u64);

impl Addresses for At {
    fn stub(&self, _: Stub, _: Ctx) -> Option<u64> {
        Some(self.0)
    }
    fn known(&self, _: u32, _: Ctx) -> Option<u64> {
        Some(self.0)
    }
    fn gates(&self, _: Ctx) -> Option<Gates> {
        Some(Gates {
            marks: 0,
            walk: self.0,
        })
    }
}

/// Areas of these lengths side by side, so that one stub is in reach of all.
fn areas<const N: usize>(megabytes: [usize; N]) -> (u64, [Area; N]) {
    #[repr(align(16384))]
    #[derive(Clone, Copy)]
    #[expect(dead_code, reason = "it is read by address")]
    struct Chunk([u8; 16384]);
    let chunks = megabytes.iter().sum::<usize>() << 20 >> 14;
    // Not zeros, so that the memory is there before anything is timed.
    let mut rest = Vec::leak(vec![Chunk([0x90; 16384]); chunks]);
    let start = rest.as_ptr() as u64;
    let areas = megabytes.map(|megabytes| {
        let (these, others) = std::mem::take(&mut rest).split_at_mut(megabytes << 20 >> 14);
        rest = others;
        let write = NonNull::from(these).cast::<u8>();
        // SAFETY: leaked, so it lives for ever, and only the cache writes it.
        match unsafe { Area::new(write, write.as_ptr() as u64, megabytes << 20) } {
            Some(area) => area,
            None => fail("the area is refused"),
        }
    });
    (start, areas)
}

/// For each vCPU what it has found.
fn marks(cpus: usize) -> Box<[&'static MarkSet]> {
    let set = |_| {
        let set = Vec::leak((0..MARKS).map(|_| AtomicU8::new(0)).collect());
        match <&MarkSet>::try_from(&*set) {
            Ok(set) => set,
            Err(_) => fail("the marks are refused"),
        }
    };
    (0..cpus).map(set).collect()
}

/// The exit whose stub is there behind the unit's code.
fn exit(found: Found, index: usize) -> ExitId {
    ExitId(found.host + (CODE + index * EXIT_STUB) as u64 + 5)
}

struct Bench {
    cache: Cache,
    at: At,
}

impl Bench {
    fn place(&self, template: &mut Unit, unit: usize) -> Duration {
        become_unit(template, unit);
        self.put(template, unit)
    }

    fn put(&self, template: &Unit, unit: usize) -> Duration {
        let key = key(unit / UNITS_IN_PAGE);
        let start = Instant::now();
        let Ok(image) = Image::new(template, &COPY) else {
            fail("the template is no unit");
        };
        loop {
            match self
                .cache
                .place(key, self.cache.now(), None, &image, &self.at)
            {
                Ok(_) => return start.elapsed(),
                Err(PlaceError::Overtaken | PlaceError::Later) => {}
                Err(error) => fail(&format!("unit {unit}: {error:?}")),
            }
        }
    }

    /// What vCPU `cpu` finds, by a walk that it begins now.
    fn walk(&self, cpu: usize, key: &Key, space: usize, word: u32) -> Option<Found> {
        self.cache
            .find(cpu, key, word, self.cache.now(), look(space))
    }

    /// In the unit's own space.
    fn found_by(&self, cpu: usize, unit: usize) -> Found {
        let (page, word) = position(unit);
        let space = space_of(page);
        if let Some(space) = space {
            self.cache.go_to(cpu, SpaceId(space as u32));
        }
        match self.walk(cpu, &key(page), space.unwrap_or(0), word) {
            Some(found) => found,
            None => fail("a unit is not found"),
        }
    }

    fn found(&self, unit: usize) -> Found {
        self.found_by(0, unit)
    }

    fn table(&self, ctx: Ctx) -> Table {
        match self.cache.table(ctx) {
            Some(table) => table,
            None => fail("no room for a table"),
        }
    }

    fn quiet(&self) {
        (0..VCPUS).for_each(|cpu| self.cache.quiet(cpu));
    }

    /// Times `run(thread, n)`, `ops` times on each thread in each round, with another `n` each time.
    /// `before` runs before each round.
    fn time(
        &self,
        name: &str,
        (threads, rounds, ops): ([usize; 3], usize, usize),
        before: impl Fn(),
        run: impl Fn(usize, usize) + Sync,
    ) {
        print!("{name:<44}");
        let mut base = 0;
        for threads in threads {
            let mut times: Vec<f64> = (0..rounds)
                .map(|round| {
                    before();
                    let first = base + round * threads * ops;
                    round_of(threads, |thread| {
                        for n in 0..ops {
                            run(thread, first + thread * ops + n);
                        }
                    }) / ops as f64
                })
                .collect();
            base += rounds * threads * ops;
            print_times(&mut times);
        }
        println!();
    }
}

/// Runs `work` on each of the threads at once, and gives the time one took on average, in ns.
fn round_of(threads: usize, work: impl Fn(usize) + Sync) -> f64 {
    let ready = AtomicUsize::new(0);
    let took = AtomicUsize::new(0);
    let one = |thread| {
        ready.fetch_add(1, Ordering::SeqCst);
        while ready.load(Ordering::SeqCst) < threads {
            core::hint::spin_loop();
        }
        let start = Instant::now();
        work(thread);
        took.fetch_add(start.elapsed().as_nanos() as usize, Ordering::Relaxed);
    };
    std::thread::scope(|scope| {
        for thread in 1..threads {
            let one = &one;
            scope.spawn(move || one(thread));
        }
        one(0);
    });
    took.load(Ordering::Relaxed) as f64 / threads as f64
}

fn print_times(times: &mut [f64]) {
    times.sort_by(f64::total_cmp);
    print!(
        " {:>16}",
        format!("{:.0} ({:.0})", times[0], times[times.len() / 2])
    );
}

fn main() {
    assert!(
        !cache::is_for_tests(),
        "this times the tests' own work: `cargo timed` in place of `cargo bench --profile dist`"
    );
    if std::env::args().any(|arg| arg == "full") {
        return full_store();
    }
    if std::env::args().any(|arg| arg == "kept") {
        return kept();
    }
    if std::env::args().any(|arg| arg == "ranges") {
        return ranges();
    }
    if std::env::args().any(|arg| arg == "back") {
        return back_one_by_one();
    }
    if std::env::args().any(|arg| arg == "libraries") {
        return libraries();
    }
    if std::env::args().any(|arg| arg == "begins") {
        return begins();
    }
    if std::env::args().any(|arg| arg == "turns") {
        return by_turns();
    }
    if std::env::args().any(|arg| arg == "ages") {
        return ages::ages();
    }
    if std::env::args().any(|arg| arg == "holds") {
        return holds::holds();
    }
    if std::env::args().any(|arg| arg == "wakes") {
        return wakes::wakes();
    }
    if std::env::args().any(|arg| arg == "ahead") {
        return ahead();
    }
    let (link, [user, kernel, user_tables, kernel_tables]) = areas([128, 80, 16, 16]);
    let level = |code, tables| Level { code, tables };
    COUNT.store(true, Ordering::Relaxed);
    let (user, kernel) = (level(user, user_tables), level(kernel, kernel_tables));
    let b = Bench {
        cache: Cache::new(user, kernel, VCPUS, TABLE_ENTRIES)
            .marking(marks(VCPUS))
            .backed(SECOND_ENTRIES),
        at: At(link),
    };
    b.quiet();
    let start = Instant::now();
    b.table(Ctx(0));
    println!("a program's lookup tables made in {:?}", start.elapsed());
    fill(&b);
    println!(
        "{:<44} {:>16} {:>16} {:>16}",
        "ns, fastest round (median)", "1 thread", "4 threads", "8 threads"
    );
    if std::env::args().any(|arg| arg == "lines") {
        return lines(&b);
    }
    b.time(
        "place",
        (THREADS, PLACE_ROUNDS, PLACE_OPS),
        || {},
        |_, n| {
            TEMPLATE.with_borrow_mut(|template| b.place(template, nth(FILL + n)));
        },
    );
    let found: Vec<Found> = (0..UNITS).map(|unit| b.found(unit)).collect();
    if std::env::args().any(|arg| arg == "moves") {
        for (unit, from) in found.iter().enumerate() {
            for (index, to) in targets(unit).into_iter().enumerate() {
                b.cache.link(exit(*from, index), found[to]);
            }
        }
        return moves(&b);
    }
    find_and_link(&b, &found);
    nothing_to_drop(&b);
    drops(&b);
    for spaces in [1, 10, 100] {
        flush_and_return(spaces);
    }
    ranges();
    back_one_by_one();
    libraries();
    by_turns();
    begins();
    ahead();
    full_store();
    kept();
}

/// A vCPU without work makes room, a piece at a time. Whoever has something for it waits for one of them at most. All units are linked to
/// two others, and some to thousands.
fn ahead() {
    let (link, [user, kernel, user_tables, kernel_tables]) = areas([256, 2, 16, 1]);
    let level = |code, tables| Level { code, tables };
    let b = Bench {
        cache: Cache::new(
            level(user, user_tables),
            level(kernel, kernel_tables),
            1,
            TABLE_ENTRIES,
        )
        .marking(marks(1)),
        at: At(link),
    };
    let first = KERNEL_PAGES * UNITS_IN_PAGE;
    let (mut found, mut template) = (Vec::new(), template());
    let is_full = || {
        let tally = b.cache.tally();
        tally.code[0] + tally.most_code[0] / 60 > tally.most_code[0]
    };
    while !is_full() {
        for _ in 0..UNITS_IN_PAGE {
            let unit = first + found.len();
            b.place(&mut template, unit);
            found.push(b.found(unit));
        }
        let page = found.len() - UNITS_IN_PAGE..found.len();
        for (n, index) in page.flat_map(|n| [(n, 0), (n, 1)]) {
            if let Some(&to) = found.get(targets(first + n)[index] - first) {
                at_last(|| b.cache.link(exit(found[n], index), to));
            }
        }
        b.cache.quiet(0);
    }
    let mut times = Vec::new();
    loop {
        let start = Instant::now();
        let did = b.cache.make_room_ahead();
        times.push(start.elapsed().as_secs_f64() * 1e6);
        b.cache.quiet(0);
        if !did {
            break;
        }
    }
    times.sort_by(f64::total_cmp);
    println!(
        "room made ahead of need, in {} pieces of {:.0} us in the middle, {:.0} for all but a tenth and {:.0} at most",
        times.len(),
        times[times.len() / 2],
        times[times.len() * 9 / 10],
        times[times.len() - 1]
    );
    // What whoever finds no room does by itself, before it goes on.
    b.cache.free();
    let before = b.cache.tally().pages;
    let start = Instant::now();
    b.cache.make_room(&key(KERNEL_PAGES), 0, 0, &mut || false);
    println!(
        "a 64th of the room at once: {} pages in {:.1} ms",
        before - b.cache.tally().pages,
        start.elapsed().as_secs_f64() * 1e3
    );
    b.cache.quiet(0);
    b.cache.free();
    // The same for one that is called all the time.
    let mut parts = Vec::new();
    loop {
        let before = b.cache.tally().pages;
        let start = Instant::now();
        b.cache.make_room(&key(KERNEL_PAGES), 0, 0, &mut || true);
        let took = start.elapsed().as_secs_f64() * 1e6;
        parts.push(took);
        if b.cache.tally().pages == before {
            break;
        }
    }
    parts.sort_by(f64::total_cmp);
    println!(
        "the same if the vCPU is called: {} parts of {:.0} us in the middle and {:.0} at most",
        parts.len(),
        parts[parts.len() / 2],
        parts[parts.len() - 1]
    );
}

std::thread_local! {
    static TEMPLATE: std::cell::RefCell<Unit> = std::cell::RefCell::new(template());
}

/// Places the first units.
fn fill(b: &Bench) {
    let mut template = template();
    let start = Instant::now();
    let longest = (0..FILL).map(|n| b.place(&mut template, nth(n))).max();
    let took = start.elapsed().as_secs_f64();
    COUNT.store(false, Ordering::Relaxed);
    println!(
        "{FILL} units placed in {took:.1} s, the slowest in {:.1} ms\n{} bytes in {:.1} blocks for each, beside its code",
        longest.unwrap_or_default().as_secs_f64() * 1e3,
        BYTES.load(Ordering::Relaxed) / FILL,
        BLOCKS.load(Ordering::Relaxed) as f64 / FILL as f64,
    );
}

/// Asks again while others have the lock: the cache puts it off some times and waits for them then.
fn at_last(ask: impl Fn() -> bool) -> bool {
    (0..1000).any(|_| ask())
}

fn find_and_link(b: &Bench, found: &[Found]) {
    let random = |n| mix(n) % UNITS;
    let link = |n: usize| {
        let (unit, index) = (nth(n / 2), n % 2);
        let to = found[targets(unit)[index]];
        if !at_last(|| b.cache.link(exit(found[unit], index), to)) {
            fail("a link is refused");
        }
    };
    let [rounds, ops] = [25, 400];
    b.time("link", (THREADS, rounds, ops), || {}, |_, n| link(n));
    // The drops find every unit linked.
    (rounds * ops * 13..UNITS * 2).for_each(link);

    b.time(
        "find, a hit",
        (THREADS, 40, 1000),
        || {},
        |thread, n| {
            b.found_by(thread, random(n));
        },
    );
    b.time(
        "find, a miss",
        (THREADS, 40, 1000),
        || {},
        |thread, n| {
            let (page, word) = position(random(n));
            // A page with units, and one without.
            let absent = Key {
                frame: 0,
                ..key(page)
            };
            let key = if n.is_multiple_of(2) {
                key(page)
            } else {
                absent
            };
            let space = space_of(page).unwrap_or(0);
            assert!(b.walk(thread, &key, space, word + 1).is_none());
        },
    );
    // As in a program that starts, or one that a `TLBI` for all its space was for.
    b.time(
        "find, a library all of whose 3,500 pages are new",
        (THREADS, 25, 20),
        || {},
        |thread, n| {
            let space = SpaceId(thread as u32);
            b.cache.go_to(thread, space);
            b.cache.forget(Some(thread), space..=space, 0..=u64::MAX);
            for page in [KERNEL_PAGES + n % 2_000, GLOBAL_PAGES - 1 - n % 1_000] {
                assert!(b.walk(thread, &key(page), thread, 0).is_some());
            }
        },
    );
    let tables = [Ctx(0), Ctx::EL1].map(|ctx| b.table(ctx));
    b.time(
        "enter",
        (THREADS, 40, 1000),
        || {},
        |_, n| {
            let unit = random(n);
            let page = unit / UNITS_IN_PAGE;
            let table = tables[usize::from(page < KERNEL_PAGES)];
            assert!(at_last(|| b.cache.enter(table, found[unit])));
        },
    );
    // As vCPUs do that come to the same function of the kernel.
    assert!(b.cache.enter(tables[1], found[0]));
    b.time(
        "look_up, one address for all",
        (THREADS, 40, 1000),
        || {},
        |_, _| {
            let found = b.cache.look_up(tables[1], found[0].pc);
            assert!(core::hint::black_box(found).is_some());
        },
    );
    // What a vCPU does that has jumped to an address which is not in its table: of code that others run.
    let kernel = |n| &found[mix(n) % (KERNEL_PAGES * UNITS_IN_PAGE).min(1000)];
    let table = tables[1];
    b.time(
        "find and enter, 1000 units",
        (THREADS, 40, 1000),
        || {},
        |_, n| {
            let to = kernel(n);
            let (page, word) = position(mix(n) % 1000);
            let to_now = b.walk(0, &key(page), 0, word);
            assert_eq!(to_now.map(|to| to.host), Some(to.host));
            assert!(at_last(|| b.cache.enter(table, *to)));
        },
    );
    b.time(
        "follow_in, 1000 units",
        (THREADS, 40, 1000),
        || {},
        |_, n| {
            // SAFETY: nothing is dropped in this round.
            assert!(unsafe { b.cache.follow_in(0, table, kernel(n).pc) }.is_some());
        },
    );
    b.time(
        "table",
        (THREADS, 40, 1000),
        || {},
        |_, _| {
            b.table(Ctx(0));
        },
    );
    b.time(
        "origin",
        (THREADS, 40, 1000),
        || {},
        |_, n| {
            let host = found[random(n)].host + (n % CODE) as u64;
            // SAFETY: nothing is dropped in this round.
            assert!(unsafe { b.cache.origin(host) }.is_some());
        },
    );
    b.time(
        "quiet",
        (THREADS, 40, 1000),
        || {},
        |thread, _| b.cache.quiet(thread),
    );
}

/// Programs end, and begin again at other addresses. The first look for a page has the units at the last address fall asleep, and the next
/// one gets them. Each unit has two links.
fn moves(b: &Bench) {
    const FURTHER: u64 = 0x40_0000;
    let mut times = [Vec::new(), Vec::new()];
    for space in 10..90 {
        let _: Moment = b.cache.forget(None, only(space as u32), 0..=u64::MAX);
        b.quiet();
        b.cache.go_to(0, SpaceId(1000 + space as u32));
        for n in 0..SPACE_PAGES {
            let old = key(GLOBAL_PAGES + space * SPACE_PAGES + n);
            let new = Key {
                va_page: old.va_page + FURTHER,
                ..old
            };
            for (turn, times) in times.iter_mut().enumerate() {
                let start = Instant::now();
                let found = b.cache.find(0, &new, 0, b.cache.now(), |pages| {
                    for page in pages {
                        let is_there = page.key.va_page >= PROGRAM + FURTHER;
                        page.found = is_there.then_some(Mapping::PAGE);
                    }
                });
                times.push(start.elapsed().as_secs_f64() * 1e6);
                if found.is_some() != (turn == 1) {
                    fail("a page is there too early, or never");
                }
                b.quiet();
            }
        }
    }
    println!("us for a page of {UNITS_IN_PAGE} units: least, middle, and most but for a tenth");
    for (what, mut times) in ["falls asleep", "comes to another address"]
        .iter()
        .zip(times)
    {
        times.sort_by(f64::total_cmp);
        let [least, middle, most] = [0, times.len() / 2, times.len() * 9 / 10].map(|n| times[n]);
        println!("{what:<44} {least:>8.1} {middle:>8.1} {most:>8.1}");
    }
}

fn only(space: u32) -> RangeInclusive<SpaceId> {
    SpaceId(space)..=SpaceId(space)
}

/// The TLBI of a data page: in one space, or the kernel's in all.
fn drop_data_page(b: &Bench, n: usize) -> Moment {
    let page = (mix(n) % (1 << 20)) as u64 * PAGE;
    let (space, va) = if n.is_multiple_of(2) {
        (Some(only((n / 2 % SPACES) as u32)), 0x2_0000_0000 + page)
    } else {
        (None, 0xffff_fe10_0000_0000 + page)
    };
    b.cache.unmark(space.as_ref(), va..=va + PAGE - 1)
}

fn nothing_to_drop(b: &Bench) {
    let run = |_, n| {
        drop_data_page(b, n);
    };
    b.time("unmark, nothing there", (THREADS, 40, 1000), || {}, run);
    // The data of a program begins where its code ends.
    b.time(
        "unmark, code in the pages beside it",
        (THREADS, 40, 1000),
        || {},
        |_, n| {
            let va = PROGRAM + (SPACE_PAGES + mix(n) % 1000) as u64 * PAGE;
            let space = Some(only((n % SPACES) as u32));
            b.cache.unmark(space.as_ref(), va..=va + PAGE - 1);
        },
    );
    // All the addresses of programs, in a space that has no code there.
    b.time(
        "unmark, only others have code there",
        (THREADS, 20, 50),
        || {},
        |_, _| {
            let space = Some(only(SPACES as u32));
            b.cache
                .unmark(space.as_ref(), PROGRAM..=PROGRAM + 0x7fff_ffff);
        },
    );
    // vCPUs do other things between two TLBIs. What the drop costs then is the difference.
    let work = |n| {
        core::hint::black_box((0..400).fold(n, |n, _| mix(n)));
    };
    b.time(
        "400 rounds of other work",
        (THREADS, 40, 1000),
        || {},
        |_, n| work(n),
    );
    b.time(
        "unmark, nothing there, after such work",
        (THREADS, 40, 1000),
        || {},
        |thread, n| {
            work(n);
            run(thread, n);
        },
    );
    b.time(
        "drop_frame, nothing there",
        (THREADS, 40, 1000),
        || {},
        |_, n| {
            b.cache
                .drop_frame(0x20_0000_0000 + (mix(n) % (1 << 20)) as u64 * PAGE);
        },
    );

    // The last space's pages are translated over and over.
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut template = template();
            for page in (PAGES - SPACE_PAGES..PAGES).cycle() {
                let frame = key(page).frame;
                b.cache.drop_frame(frame);
                b.cache.compare(frame, b.cache.now(), &[]);
                b.quiet();
                for unit in 0..UNITS_IN_PAGE {
                    b.place(&mut template, page * UNITS_IN_PAGE + unit);
                }
                if stop.load(Ordering::Relaxed) {
                    return;
                }
            }
        });
        b.time(
            "the same mapping, beside one that translates",
            (BESIDE, 40, 1000),
            || {},
            run,
        );
        stop.store(true, Ordering::Relaxed);
    });

    b.quiet();
    for space in SPACES - 8..SPACES - 1 {
        b.cache
            .unmark(Some(&only(space as u32)), PROGRAM..=PROGRAM + 0x7fff_ffff);
    }
    // vCPU 8 is not quiet.
    let name = "the same, 10,500 units just shut";
    b.time(
        name,
        (THREADS, 20, 50),
        || (0..8).for_each(|cpu| b.cache.quiet(cpu)),
        run,
    );
    b.quiet();
}

/// A program's `ic ivau` and the `dsb` behind it, for lines whose words are the same as before.
fn lines(b: &Bench) {
    b.time(
        "drop_lines, one line, 50 units",
        (THREADS, 10, 1000),
        || b.quiet(),
        |_, n| {
            let lines = Lines::of(key(0).frame + (n % 256) as u64 * LINE);
            b.cache.drop_lines(&lines, |_, words| {
                words.copy_from_slice(&COPY[..words.len()]);
                true
            });
        },
    );
}

fn drops(b: &Bench) {
    let quiet = || b.quiet();
    b.time(
        "drop_frame, 50 units, global",
        (THREADS, 10, 4),
        quiet,
        |_, n| {
            b.cache.drop_frame(key(n * 1009 % GLOBAL_PAGES).frame);
        },
    );
    // The spaces before the 60th.
    b.time(
        "drop_frame, 50 units, a program's",
        (THREADS, 10, 4),
        quiet,
        |_, n| {
            b.cache
                .drop_frame(key(GLOBAL_PAGES + n * 1009 % (60 * SPACE_PAGES)).frame);
        },
    );
    // As a kernel does it: each line of the page, then someone runs it, and nothing has changed.
    b.time(
        "drop_frame, 50 units asleep",
        (THREADS, 10, 1000),
        quiet,
        |_, _| {
            b.cache.drop_frame(key(0).frame);
        },
    );
    b.time(
        "drop_frame and compare, 50 units of the same words",
        (THREADS, 10, 100),
        quiet,
        |_, _| {
            b.cache.drop_frame(key(0).frame);
            b.cache.compare(key(0).frame, b.cache.now(), &COPY);
            // Not there if another thread has dropped it again by now.
            let _: Option<Found> = b.walk(0, &key(0), 0, 0);
        },
    );
    lines(b);

    let timed = |run: &dyn Fn()| {
        let start = Instant::now();
        run();
        start.elapsed().as_nanos() as f64
    };
    let end = |space| {
        b.cache.forget(None, only(space), 0..=u64::MAX);
    };
    // Its last vCPU has found all that it has.
    let begin = |space: u32| {
        let first = GLOBAL_PAGES + space as usize * SPACE_PAGES;
        for page in first..first + SPACE_PAGES {
            b.found(page * UNITS_IN_PAGE);
        }
    };
    // What waits to be freed is freed by whoever comes first.
    let next = || {
        drop_data_page(b, 0);
        b.table(Ctx(0));
    };
    let (mut ends, mut nexts, mut waits) = (Vec::new(), Vec::new(), Vec::new());
    for space in 60..75 {
        begin(space);
        ends.push(timed(&|| end(space)));
        b.quiet();
        nexts.push(timed(&next));
    }
    for space in 75..90 {
        begin(space);
        waits.push(longest_wait(b, || end(space)));
        b.quiet();
    }
    print_row("forget, 1500 units", &mut ends);
    print_row("the first call after every vCPU left them", &mut nexts);
    print_row("the longest wait of another vCPU meanwhile", &mut waits);

    let mut took = 0.0;
    let wait = longest_wait(b, || {
        took = timed(&|| {
            b.cache.unmark(None, 0..=u64::MAX);
        });
    });
    print_row("unmark, everything", &mut [took]);
    print_row("the longest wait of another vCPU meanwhile", &mut [wait]);
    let but_one = || (0..8).for_each(|cpu| b.cache.quiet(cpu));
    let name = "unmark, nothing, before all have left";
    b.time(name, (THREADS, 3, 5), but_one, |_, n| {
        drop_data_page(b, n);
    });
    b.quiet();
    print_row("the first call after", &mut [timed(&next)]);
}

/// What macOS does at a switch between two programs with other libraries: a TLBI of 44 pages with code that
/// all spaces share. Then a vCPU comes back to them: whatever led there still does, and it walks to all of them at the
/// first. All of the `spaces` have found them, and have the same entries in their tables.
fn flush_and_return(spaces: usize) {
    const COUNT: usize = 44;
    const LINKS: usize = 177;
    const ENTRIES: usize = 105;
    let (at, [user, kernel, user_tables, kernel_tables]) = areas([4, 1, 16, 1]);
    let level = |code, tables| Level { code, tables };
    let (user, kernel) = (level(user, user_tables), level(kernel, kernel_tables));
    let b = Bench {
        cache: Cache::new(user, kernel, 1, TABLE_ENTRIES).marking(marks(1)),
        at: At(at),
    };
    let first = KERNEL_PAGES * UNITS_IN_PAGE;
    // Every unit's second exit goes to the same place in the next page.
    let next = |n: usize| (n + UNITS_IN_PAGE) % (COUNT * UNITS_IN_PAGE);
    let mut template = template();
    for n in 0..COUNT * UNITS_IN_PAGE {
        become_unit(&mut template, first + n);
        let page = key((first + n) / UNITS_IN_PAGE).va_page;
        let target = pc(first + next(n)).wrapping_sub(page);
        template.exits[1].target = target.cast_signed();
        b.put(&template, first + n);
    }
    let nth = |n: usize| n * 499 % (COUNT * UNITS_IN_PAGE);
    let enter = |space: usize| {
        b.cache.go_to(0, SpaceId(space as u32));
        let table = b.table(Ctx(0));
        for n in 0..ENTRIES {
            let to = b.found(first + nth(n));
            if !at_last(|| b.cache.enter(table, to)) {
                fail("an entry is refused");
            }
        }
    };
    let links = || {
        for n in 0..LINKS {
            let (from, to) = (b.found(first + nth(n)), b.found(first + next(nth(n))));
            if !at_last(|| b.cache.link(exit(from, 1), to)) {
                fail("a link is refused");
            }
        }
    };
    let (start, end) = (key(KERNEL_PAGES), key(KERNEL_PAGES + COUNT - 1));
    let (mut flushes, mut returns) = (Vec::new(), Vec::new());
    for round in 0..21 {
        (1..spaces).for_each(enter);
        b.cache.go_to(0, SpaceId(0));
        let begin = Instant::now();
        b.found(first);
        let back = begin.elapsed().as_nanos() as f64;
        links();
        enter(0);
        b.cache.quiet(0);
        let begin = Instant::now();
        b.cache.unmark(None, start.va_page..=end.va_page + PAGE - 1);
        if round > 0 {
            flushes.push(begin.elapsed().as_nanos() as f64);
            returns.push(back);
        }
        b.cache.quiet(0);
    }
    print_row(&format!("flush of 44 pages, {spaces} spaces"), &mut flushes);
    print_row("the way back", &mut returns);
}

/// What macOS does when a program ends: a TLBI of its ASID for all addresses of the libraries that all have in common, and some
/// tens of them in a row. The numbers are those of a start with five programs opened (2026-12-27): at each it met 4,400 runs
/// of such pages, 30 for each of ARM's last tables, as programs have different pages there.
fn ranges() {
    const TABLES: usize = 147;
    const RUNS: usize = 30;
    const PAGES_IN_RUN: usize = 8;
    /// A table of the last level is for 32 MiB.
    const IN_TABLE: usize = (32 << 20) / PAGE as usize;
    const CPUS: usize = 4;
    let key = |table: usize, run: usize, page: usize| {
        let at = (table * IN_TABLE + page * RUNS + run) as u64;
        Key {
            frame: 0x8_0000_0000 + at * PAGE,
            va_page: LIBRARIES + at * PAGE,
            ctx: Ctx(0),
        }
    };
    // Program `n` has the pages of every table's run `n`.
    let look = |program: usize| {
        move |pages: &mut [Asked]| {
            for page in pages {
                let n = ((page.key.va_page - LIBRARIES) / PAGE) as usize % IN_TABLE;
                page.found = (n % RUNS == program).then_some(Mapping {
                    global: true,
                    ..Mapping::PAGE
                });
            }
        }
    };
    let (at, [user, kernel, user_tables, kernel_tables]) = areas([64, 1, 16, 1]);
    let level = |code, tables| Level { code, tables };
    let (user, kernel) = (level(user, user_tables), level(kernel, kernel_tables));
    let b = Bench {
        cache: Cache::new(user, kernel, CPUS, TABLE_ENTRIES).marking(marks(CPUS)),
        at: At(at),
    };
    let mut template = template();
    let all = (0..TABLES).flat_map(|table| (0..RUNS).map(move |run| (table, run)));
    let find = |cpu: usize, (table, run): (usize, usize)| {
        b.cache.go_to(cpu, SpaceId(run as u32));
        for page in 0..PAGES_IN_RUN {
            let key = key(table, run, page);
            if b.cache
                .find(cpu, &key, 0, b.cache.now(), look(run))
                .is_none()
            {
                fail("a page is not found");
            }
        }
    };
    for (table, run) in all.clone() {
        for page in 0..PAGES_IN_RUN {
            let key = key(table, run, page);
            become_unit(&mut template, 0);
            let Ok(image) = Image::new(&template, &COPY) else {
                fail("the template is no unit");
            };
            if let Err(error) = b.cache.place(key, b.cache.now(), None, &image, &b.at) {
                fail(&format!("table {table}, run {run}: {error:?}"));
            }
        }
        find(0, (table, run));
    }
    let quiet = || (0..CPUS).for_each(|cpu| b.cache.quiet(cpu));
    let end = |tables: usize| {
        let range = LIBRARIES..=LIBRARIES + ((tables * IN_TABLE) as u64) * PAGE - 1;
        let begin = Instant::now();
        b.cache.unmark(Some(&only(RUNS as u32)), range);
        let took = begin.elapsed().as_nanos() as f64;
        quiet();
        took
    };
    // As macOS does it for the libraries of a program that ends: the first table of each range, how many, and the part of the last one.
    let as_macos = || {
        let large = [(0, 64, 1), (64, 16, 1), (80, 6, 1), (86, 6, 1)];
        let all = large.into_iter().chain((92..106).map(|n| (n, 1, 1)));
        let all = all.chain((106..110).map(|n| (n, 1, 40)));
        let begin = Instant::now();
        for (first, tables, part) in all {
            let first = LIBRARIES + (first * IN_TABLE) as u64 * PAGE;
            let len = (tables * IN_TABLE / part) as u64 * PAGE;
            b.cache
                .unmark(Some(&only(RUNS as u32)), first..=first + len - 1);
        }
        let took = begin.elapsed().as_nanos() as f64;
        quiet();
        took
    };
    println!("{} runs in {} tables", TABLES * RUNS, TABLES);
    for (what, marked) in [
        ("nothing found since the last", 0),
        ("500 runs found by each", 500),
    ] {
        for tables in [TABLES, TABLES / 8] {
            let mut times = Vec::new();
            for round in 0..41 {
                for cpu in 0..CPUS {
                    let first = mix(round * CPUS + cpu) % (TABLES * RUNS);
                    let its = all.clone().cycle().skip(first).step_by(7).take(marked);
                    its.for_each(|run| find(cpu, run));
                }
                quiet();
                times.push(end(tables));
            }
            print_row(&format!("TLBI of {tables} tables, {what}"), &mut times);
        }
        let mut times = Vec::new();
        for round in 0..41 {
            for cpu in 0..CPUS {
                let first = mix(round * CPUS + cpu) % (TABLES * RUNS);
                let its = all.clone().cycle().skip(first).step_by(7).take(marked);
                its.for_each(|run| find(cpu, run));
            }
            quiet();
            times.push(as_macos());
        }
        print_row(&format!("22 TLBIs as macOS sends, {what}"), &mut times);
    }
    // One program goes on, a page of each of its runs after the other, as others end: ten a second as a script runs or apps open.
    let entries = (0..TABLES * IN_TABLE).map(|n| AtomicUsize::new(n + 1));
    let mut own = Entries {
        entries: entries.collect(),
        first: LIBRARIES,
        every: RUNS,
        calls: 0,
        words: 0,
    };
    b.cache.go_to(1, SpaceId(0));
    let mut goes_on = || {
        let (mut shut, mut open) = (0, 0);
        own.words = 0;
        let begin = Instant::now();
        for table in 0..TABLES {
            for page in 0..PAGES_IN_RUN {
                let calls = own.calls;
                let key = key(table, 0, page);
                if b.cache
                    .find_by(1, &key, 0, b.cache.now(), &mut own)
                    .is_none()
                {
                    fail("a page is not found");
                }
                b.cache.give_back_taken(1, &mut own);
                let was_shut = own.calls != calls;
                (shut, open) = (shut + usize::from(was_shut), open + usize::from(!was_shut));
            }
        }
        (begin.elapsed().as_nanos() as f64, shut, open, own.words)
    };
    goes_on();
    let (mut ends, mut times, mut counts) = (Vec::new(), Vec::new(), [0; 3]);
    for _ in 0..41 {
        ends.push(end(TABLES));
        let (took, shut, open, words) = goes_on();
        times.push(took);
        counts = [shut, open, words];
    }
    let (_, shut, _, _) = goes_on();
    print_row("a program ends", &mut ends);
    print_row("another goes on in its runs", &mut times);
    let [now, open, words] = counts;
    println!(
        "  gates shut for it: {now}, open: {open}, entries read: {words}; without an end shut: {shut}"
    );
}

/// A program's tables in memory, where what it has at an address is one word.
struct Entries {
    entries: Vec<AtomicUsize>,
    first: u64,
    /// The program has one page of so many.
    every: usize,
    calls: usize,
    words: usize,
}

impl Entries {
    fn says(&self, va: u64) -> (usize, u64) {
        let n = ((va - self.first) / PAGE) as usize;
        (n, self.entries[n].load(Ordering::Relaxed) as u64)
    }
}

impl Walks for Entries {
    fn look(&mut self, pages: &mut [Asked]) {
        self.calls += 1;
        self.words += pages.len();
        for page in pages {
            let (n, says) = self.says(page.key.va_page);
            let in_table = ((32 << 20) / PAGE) as usize;
            let found = (n % in_table).is_multiple_of(self.every);
            page.found = found.then_some(Mapping {
                global: true,
                ..Mapping::PAGE
            });
            page.entry = found.then_some(Said {
                table: (n / in_table) as u64,
                means: 0,
                at: (n % in_table) as u16,
                says,
            });
        }
    }

    fn compare(&mut self, looks: &mut [Look]) {
        self.calls += 1;
        for look in looks {
            look.is_same = Some(true);
            for its in &look.says.tables {
                let table = its.va >> 25 << 25;
                let is_as_before =
                    |&(at, says): &(u16, u64)| self.says(table + u64::from(at) * PAGE).1 == says;
                if !its.entries().iter().all(is_as_before) {
                    look.is_same = Some(false);
                }
                self.words += its.entries().len();
            }
        }
    }
}

/// A kernel takes a run's entries away, as it does to see which pages are used, or as it wants their memory. Then they come back one by
/// one, as somebody needs them, while three other vCPUs want nothing but the cache's lock.
fn back_one_by_one() {
    const UNITS: usize = 8;
    const LIBRARY: u64 = 0x1_8000_0000;
    let key = |page: usize| Key {
        frame: 0x8_0000_0000 + page as u64 * PAGE,
        va_page: LIBRARY + page as u64 * PAGE,
        ctx: Ctx(0),
    };
    println!(
        "pages of a run that come back one by one: ns for each, and three others' waits for the lock, mean and longest of a round"
    );
    let mut template = template();
    for pages in [64, 256, 1024] {
        let mut times = [const { Vec::new() }; 3];
        for _ in 0..11 {
            let (at, [user, kernel, user_tables, kernel_tables]) = areas([64, 1, 16, 1]);
            let level = |code, tables| Level { code, tables };
            let (user, kernel) = (level(user, user_tables), level(kernel, kernel_tables));
            let b = Bench {
                cache: Cache::new(user, kernel, 4, TABLE_ENTRIES).marking(marks(4)),
                at: At(at),
            };
            for n in 0..pages * UNITS {
                become_unit(&mut template, n % UNITS);
                let Ok(image) = Image::new(&template, &COPY) else {
                    fail("the template is no unit");
                };
                let key = key(n / UNITS);
                if let Err(error) = b.cache.place(key, b.cache.now(), None, &image, &b.at) {
                    fail(&format!("unit {n}: {error:?}"));
                }
            }
            let find = |cpu: usize, page: usize, there: usize| {
                let look = |pages: &mut [Asked]| {
                    for page in pages {
                        let n = ((page.key.va_page - LIBRARY) / PAGE) as usize;
                        page.found = (n < there).then_some(Mapping {
                            global: true,
                            ..Mapping::PAGE
                        });
                    }
                };
                b.cache.find(cpu, &key(page), 0, b.cache.now(), look)
            };
            let all = |there: fn(usize, usize) -> usize| {
                for page in 0..pages {
                    if find(0, page, there(page, pages)).is_none() {
                        fail("a page is not found");
                    }
                }
            };
            all(|_, pages| pages);
            for page in 0..pages {
                let at = key(page).va_page;
                b.cache.unmark(None, at..=at);
            }
            b.cache.quiet(0);
            let done = AtomicBool::new(false);
            let ready = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                let others = [1, 2, 3].map(|cpu| {
                    let (done, ready, find) = (&done, &ready, &find);
                    scope.spawn(move || {
                        let (mut sum, mut longest, mut n) = (0.0, 0.0f64, 0.0);
                        ready.fetch_add(1, Ordering::SeqCst);
                        while !done.load(Ordering::Relaxed) {
                            // A page that the cache does not have: whether it does is asked under the lock.
                            let begin = Instant::now();
                            core::hint::black_box(find(cpu, pages + cpu, 0));
                            let took = begin.elapsed().as_nanos() as f64;
                            (sum, longest, n) = (sum + took, longest.max(took), n + 1.0);
                            for _ in 0..1000 {
                                core::hint::spin_loop();
                            }
                        }
                        (sum / n, longest)
                    })
                });
                while ready.load(Ordering::SeqCst) < 3 {
                    core::hint::spin_loop();
                }
                let begin = Instant::now();
                all(|page, _| page + 1);
                times[0].push(begin.elapsed().as_nanos() as f64 / pages as f64);
                done.store(true, Ordering::Relaxed);
                let waits = others.map(|other| other.join().unwrap_or((f64::NAN, f64::NAN)));
                times[1].push(waits.iter().map(|its| its.0).sum::<f64>() / 3.0);
                times[2].push(waits.iter().map(|its| its.1).fold(0.0, f64::max));
            });
        }
        for (what, times) in ["", ", mean wait", ", longest wait"].iter().zip(&mut times) {
            print_row(&format!("{pages} pages{what}"), times);
        }
    }
}

/// A program starts beside three others that go on, and finds code of the libraries that all have in common: one page at each of
/// ARM's last tables is of a run of 56, of which it has other pages in three places, and one is asleep. The others do TLBIs of an address
/// with code of theirs. The numbers are those of a start with Safari and a page loaded (2026-12-27): 377,614 times a vCPU came to a run
/// that was new to it, of 56 pages in the middle.
fn libraries() {
    const ROUNDS: usize = 20;
    const TABLES: usize = 60;
    const PAGES_IN_RUN: usize = 56;
    const IN_TABLE: usize = (32 << 20) / PAGE as usize;
    const CPUS: usize = 4;
    let key = |table: usize, page: usize| {
        let at = (table * IN_TABLE + page * 9) as u64;
        Key {
            frame: 0x8_0000_0000 + at * PAGE,
            va_page: LIBRARIES + at * PAGE,
            ctx: Ctx(0),
        }
    };
    // ARM's tables are somewhere in memory, and a walk reads three, one after the other. In macOS such a page took some 0.4 us.
    let memory: Vec<AtomicUsize> = (0..64 << 17).map(|n| AtomicUsize::new(mix(n))).collect();
    let look = |is_new: bool| {
        let memory = &memory;
        move |pages: &mut [Asked]| {
            for page in pages {
                let at = (page.key.va_page - LIBRARIES) / PAGE;
                let n = at as usize % IN_TABLE / 9;
                let read = |at: usize, _| memory[at % memory.len()].load(Ordering::Relaxed);
                core::hint::black_box((0..3).fold(mix(at as usize), read));
                let has = !is_new || !matches!(n, 20 | 30 | 40);
                page.found = has.then_some(Mapping {
                    global: true,
                    ..Mapping::PAGE
                });
            }
        }
    };
    let (at, [user, kernel, user_tables, kernel_tables]) = areas([64, 1, 16, 1]);
    let level = |code, tables| Level { code, tables };
    let (user, kernel) = (level(user, user_tables), level(kernel, kernel_tables));
    let b = Bench {
        cache: Cache::new(user, kernel, CPUS, TABLE_ENTRIES).marking(marks(CPUS)),
        at: At(at),
    };
    let mut template = template();
    become_unit(&mut template, 0);
    let Ok(image) = Image::new(&template, &COPY) else {
        fail("the template is no unit");
    };
    let find = |cpu: usize, key: &Key, is_new| {
        let found = b.cache.find(cpu, key, 0, b.cache.now(), look(is_new));
        if found.is_none() {
            fail("a page is not found");
        }
    };
    for table in 0..ROUNDS * TABLES {
        // The last one is asleep: nobody has found it yet.
        for page in 0..=PAGES_IN_RUN {
            let key = key(table, page);
            if let Err(error) = b.cache.place(key, b.cache.now(), None, &image, &b.at) {
                fail(&format!("table {table}: {error:?}"));
            }
            if page < PAGES_IN_RUN {
                find(1, &key, false);
            }
        }
    }
    let (mut starts, mut waits) = (Vec::new(), Vec::new());
    for round in 0..ROUNDS {
        (0..CPUS).for_each(|cpu| b.cache.quiet(cpu));
        let (ready, done) = (AtomicUsize::new(0), AtomicBool::new(false));
        std::thread::scope(|scope| {
            let others = [1, 2, 3].map(|cpu| {
                let (b, ready, done) = (&b, &ready, &done);
                // Of a round that is over, each its own.
                let va = key((round + ROUNDS - 1) % ROUNDS * TABLES + cpu, 0).va_page;
                scope.spawn(move || {
                    let mut took = Vec::with_capacity(1 << 20);
                    ready.fetch_add(1, Ordering::SeqCst);
                    while !done.load(Ordering::Relaxed) {
                        let begin = Instant::now();
                        b.cache.unmark(None, va..=va);
                        took.push(begin.elapsed().as_nanos() as f64);
                        b.cache.quiet(cpu);
                        (0..200).for_each(|_| core::hint::spin_loop());
                    }
                    took
                })
            });
            while ready.load(Ordering::SeqCst) < 3 {
                core::hint::spin_loop();
            }
            let begin = Instant::now();
            for table in round * TABLES..(round + 1) * TABLES {
                find(0, &key(table, 0), true);
                find(0, &key(table, PAGES_IN_RUN), true);
            }
            starts.push(begin.elapsed().as_nanos() as f64 / TABLES as f64);
            done.store(true, Ordering::Relaxed);
            for other in others {
                waits.extend(other.join().unwrap_or_default());
            }
        });
    }
    print_row("a new program's two pages at a table", &mut starts);
    waits.sort_by(f64::total_cmp);
    let of = |part: f64| waits[((waits.len() - 1) as f64 * part) as usize];
    println!(
        "{} TLBIs by others meanwhile: middle {:.0}, 90 % {:.0}, 99 % {:.0}, 99.9 % {:.0}, longest {:.0}, all {:.0} us; split {:?}",
        waits.len(),
        of(0.5),
        of(0.9),
        of(0.99),
        of(0.999),
        of(1.0),
        waits.iter().sum::<f64>() / 1e3,
        b.cache.tally().split,
    );
}

/// A large program begins: eight vCPUs run its processes at once, which share a file of 200 MB of code. Some others have run half of what
/// they need, on all vCPUs. Each has tables of its own, and a page is in them from the first time that it goes there, so that what is one
/// run for the first is none for the others. A vCPU goes from one process to another after some pages, as threads do. Between two pages
/// each has some guest code to run, and what counts is the longest time in which none of the eight had any: the machine stands still then.
/// Each vCPU has a timer as well, and waits for nothing longer than for what it does as that comes.
fn begins() {
    println!(
        "a large program begins on 8 vCPUs, 3 rounds: us at most without guest code on any, all such times over 200 us, all \
         together; of 1,000 calls of a vCPU how many it comes to 200 us late; runs parted, pages moved"
    );
    let none = |_| false;
    // As in a program that has begun, and goes on to what it hasn't had yet.
    let half = |page| mix(page * 5).is_multiple_of(2);
    for (what, processes, is_mapped) in [
        (
            "3 processes behind one",
            (1, 3),
            &none as &(dyn Fn(usize) -> bool + Sync),
        ),
        ("3 processes behind 10", (10, 3), &none),
        ("10 processes behind 10", (10, 10), &none),
        ("3 behind 10, half mapped before", (10, 3), &half),
        ("3 behind 10, all mapped before", (10, 3), &|_| true),
    ] {
        print!("{what:<32}");
        for _ in 0..3 {
            let [longest, stood, took, late, runs, pages] = begins_once(processes, is_mapped);
            print!(
                " {longest:>7.0} {stood:>7.0} {took:>7.0} {late:>6.0} {runs:>5.0} {pages:>5.0} |"
            );
        }
        println!();
    }
}

/// A vCPU's timer, and the way it finds what it looks for meanwhile.
struct Timed<'a> {
    b: &'a Bench,
    cpu: usize,
    due: Instant,
    /// How often it was called while it did something else than run code, and came 200 us later or more.
    called: [usize; 2],
    /// The program that it runs, and which pages each program has mapped.
    process: usize,
    mapped: &'a [Vec<AtomicBool>],
}

impl Timed<'_> {
    const EACH: Duration = Duration::from_millis(1);
    const LATE: Duration = Duration::from_micros(200);
    const FILE: u64 = 0x1_4000_0000;
    const UNITS: usize = 20;
    /// A fault maps the pages beside its own as well.
    const MAPPED_AT_ONCE: usize = 4;

    /// Code is in two of three pages of the file.
    fn at(page: usize) -> Key {
        let at = (page * 3 / 2) as u64 * PAGE;
        Key {
            frame: 0x8_0000_0000 + at,
            va_page: Self::FILE + at,
            ctx: Ctx(0),
        }
    }

    fn goes_to(&mut self, process: usize) {
        self.process = process;
        self.b.cache.go_to(self.cpu, SpaceId(process as u32));
    }

    fn maps(&self, page: usize) {
        self.mapped[self.process][page].store(true, Ordering::Release);
    }

    /// Where a page's unit goes on: most go to few.
    fn target(page: usize, unit: usize) -> usize {
        let random = (mix(page * Self::UNITS + unit) % 1000) as f64 / 1000.0;
        (random.powi(3) * page as f64) as usize
    }

    fn find(&mut self, page: usize, unit: usize) -> Option<Found> {
        let (_, word) = position(unit);
        let (cache, cpu) = (&self.b.cache, self.cpu);
        cache.find_by(cpu, &Self::at(page), word, cache.now(), self)
    }

    /// Between two things that it does.
    fn breathe(&mut self) {
        let now = Instant::now();
        if now >= self.due {
            self.called[0] += 1;
            self.called[1] += usize::from(now - self.due >= Self::LATE);
            self.b.cache.quiet(self.cpu);
            self.due = now + Self::EACH;
        }
    }

    /// Goes to a page, whose units are made if nobody has, and from each of them on.
    fn comes(&mut self, page: usize, template: &mut Unit) {
        let (b, key) = (self.b, Self::at(page));
        let near = page / Self::MAPPED_AT_ONCE * Self::MAPPED_AT_ONCE;
        let last = self.mapped[self.process].len();
        (near..last.min(near + Self::MAPPED_AT_ONCE)).for_each(|page| self.maps(page));
        while self.find(page, 0).is_none() {
            self.breathe();
            if !b.cache.is_new(&key) {
                continue;
            }
            for unit in 0..Self::UNITS {
                become_unit(template, unit);
                let (_, word) = position(unit);
                let to = Self::at(Self::target(page, unit)).va_page + u64::from(word) * 4;
                template.exits[1].target = to.wrapping_sub(key.va_page).cast_signed();
                let Ok(image) = Image::new(template, &COPY) else {
                    fail("the template is no unit");
                };
                if let Err(error) = b.cache.place(key, b.cache.now(), None, &image, &b.at) {
                    fail(&format!("page {page}: {error:?}"));
                }
                self.breathe();
            }
        }
        for unit in 0..Self::UNITS {
            let to = Self::target(page, unit);
            if b.cache.is_new(&Self::at(to)) {
                continue;
            }
            self.maps(to);
            if let Some(from) = self.find(page, unit)
                && let Some(to) = self.find(to, unit)
            {
                b.cache.link(exit(from, 1), to);
            }
            self.breathe();
        }
    }
}

impl Walks for Timed<'_> {
    fn look(&mut self, pages: &mut [Asked]) {
        for page in pages {
            let n = (page.key.va_page - Self::FILE) / PAGE;
            let n = (n as usize * 2).div_ceil(3);
            let has = self.mapped[self.process][n].load(Ordering::Acquire);
            page.found = has.then_some(Mapping::PAGE);
        }
    }

    fn compare(&mut self, _: &mut [Look]) {}

    fn is_called(&mut self) -> bool {
        Instant::now() >= self.due
    }
}

fn begins_once(
    (older, processes): (usize, usize),
    is_mapped: &(dyn Fn(usize) -> bool + Sync),
) -> [f64; 6] {
    const CPUS: usize = 8;
    const PAGES: usize = 8_000;
    const PAGES_IN_TURN: usize = 16;
    /// What a fault of the guest's and the code of a page take.
    const GUEST: Duration = Duration::from_micros(30);
    let (stubs, [user, kernel, user_tables, kernel_tables]) = areas([128, 1, 16, 1]);
    let level = |code, tables| Level { code, tables };
    let (user, kernel) = (level(user, user_tables), level(kernel, kernel_tables));
    let b = Bench {
        cache: Cache::new(user, kernel, CPUS, TABLE_ENTRIES).marking(marks(CPUS)),
        at: At(stubs),
    };
    let mapped: Vec<Vec<AtomicBool>> = (0..processes + older)
        .map(|_| {
            (0..PAGES)
                .map(|page| AtomicBool::new(is_mapped(page)))
                .collect()
        })
        .collect();
    // One in four is needed by one process and not by another. The older ones have run every second page of those that one needs.
    let needs = |process: usize, page: usize| {
        !mix(page * 16 + process.min(processes)).is_multiple_of(4)
            && (process < processes || mix(page).is_multiple_of(2))
    };
    let timed = |cpu: usize| Timed {
        b: &b,
        cpu,
        due: Instant::now() + Timed::EACH,
        called: [0; 2],
        process: 0,
        mapped: &mapped,
    };
    let mut first = template();
    for (process, its) in mapped.iter().enumerate().skip(processes) {
        for page in (0..PAGES).filter(|&page| needs(process, page)) {
            its[page].store(true, Ordering::Release);
        }
        for cpu in 0..CPUS {
            let mut vcpu = timed(cpu);
            vcpu.goes_to(process);
            for page in (0..PAGES).filter(|&page| needs(process, page)) {
                vcpu.comes(page, &mut first);
                b.cache.quiet(cpu);
            }
        }
    }
    let before = b.cache.tally().split;
    let ready = AtomicUsize::new(0);
    let ways: Vec<AtomicUsize> = (0..processes).map(|_| AtomicUsize::new(0)).collect();
    let begin = Instant::now();
    let mut called = [0; 2];
    let mut ran: Vec<(Duration, Duration)> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..CPUS)
            .map(|cpu| {
                let (b, ready, ways, needs, timed) = (&b, &ready, &ways, &needs, &timed);
                scope.spawn(move || {
                    let mut template = template();
                    let mut ran = Vec::with_capacity(PAGES);
                    b.cache.quiet(cpu);
                    ready.fetch_add(1, Ordering::SeqCst);
                    while ready.load(Ordering::SeqCst) < CPUS {
                        core::hint::spin_loop();
                    }
                    let mut vcpu = timed(cpu);
                    for turn in 0.. {
                        if turn % PAGES_IN_TURN == 0 {
                            vcpu.goes_to(mix(turn * CPUS + cpu) % processes);
                        }
                        let process = vcpu.process;
                        // The next that this process needs, or none if it is through, as the others soon are.
                        let next = || ways[process].fetch_add(1, Ordering::Relaxed);
                        let page = core::iter::from_fn(|| Some(next()))
                            .find(|&page| page >= PAGES || needs(process, page));
                        let Some(page) = page.filter(|&page| page < PAGES) else {
                            break;
                        };
                        vcpu.comes(page, &mut template);
                        let from = begin.elapsed();
                        while begin.elapsed() < from + GUEST {
                            core::hint::spin_loop();
                        }
                        ran.push((from, begin.elapsed()));
                        b.cache.quiet(cpu);
                        // Guest code is left at once.
                        vcpu.due = vcpu.due.max(Instant::now());
                    }
                    b.cache.away(cpu);
                    (ran, vcpu.called)
                })
            })
            .collect();
        let all = all.into_iter().map(|one| one.join().unwrap_or_default());
        let each = all.map(|(ran, its)| {
            (0..2).for_each(|n| called[n] += its[n]);
            ran
        });
        each.flatten().collect()
    });
    ran.sort_unstable();
    let us = |time: Duration| time.as_secs_f64() * 1e6;
    let start = ran.first().map_or(Duration::ZERO, |&(from, _)| from);
    let (mut until, mut longest, mut stood) = (start, 0.0, 0.0);
    for (from, to) in ran {
        let gap = us(from.saturating_sub(until));
        longest = gap.max(longest);
        stood += if gap > 200.0 { gap } else { 0.0 };
        until = until.max(to);
    }
    let [runs, pages] = b.cache.tally().split;
    let split = [runs - before[0], pages - before[1]].map(|count| count as f64);
    let took = us(until - start);
    [
        longest,
        stood,
        took,
        1e3 * called[1] as f64 / called[0].max(1) as f64,
        split[0],
        split[1],
    ]
}

/// Programs with other libraries at the same addresses take turns on each vCPU, and the kernel does a TLBI of all in between, as macOS does
/// 1,500 times a second while a window is dragged. A vCPU has code of so many tables of the last level by each of three sets: 50 runs come
/// back each time, and 75 of its records are of the other two sets (27.3, 2026-12-27: 46 to 52, and 58 to 87).
fn by_turns() {
    for (cold, knows) in [(0, false), (0, true), (48 << 20, false), (48 << 20, true)] {
        let how = if knows {
            "a word tells that nobody wrote"
        } else {
            "all entries are read"
        };
        println!("{} MiB of others read between two turns, {how}", cold >> 20);
        by_turns_with(cold, knows);
    }
}

fn by_turns_with(cold: usize, knows: bool) {
    const TURNS: usize = 60;
    const TABLES: usize = 50;
    const PAGES_IN_RUN: usize = 40;
    const IN_TABLE: usize = (32 << 20) / PAGE as usize;
    const CPUS: usize = 8;
    /// The third set has code by every other table.
    const SETS: usize = 3;
    let has = |set: usize, table: usize| set < 2 || table.is_multiple_of(2);
    let key = |set: usize, table: usize, page: usize| {
        // Some 40 pages here and there in the table, as a library's hot ones are.
        let at = (table * IN_TABLE + page * 40 + mix(table * 64 + page) % 40) as u64;
        Key {
            frame: (0x8 + set as u64) << 32 | (at * PAGE),
            va_page: LIBRARIES + at * PAGE,
            ctx: Ctx(0),
        }
    };
    // For each set a table of the tables, and those.
    let words = (0..SETS * (TABLES + 1) * IN_TABLE).map(|n| AtomicUsize::new(n + 1));
    let memory: Vec<AtomicUsize> = words.collect();
    let pages = 0..memory.len() / 512 + 4;
    let words_of_pages: Vec<AtomicU64> = pages.map(|_| AtomicU64::new(8)).collect();
    let (at, [user, kernel, user_tables, kernel_tables]) = areas([64, 1, 16, 1]);
    let level = |code, tables| Level { code, tables };
    let (user, kernel) = (level(user, user_tables), level(kernel, kernel_tables));
    let b = Bench {
        cache: Cache::new(user, kernel, CPUS, TABLE_ENTRIES).marking(marks(CPUS)),
        at: At(at),
    };
    let mut template = template();
    become_unit(&mut template, 0);
    let Ok(image) = Image::new(&template, &COPY) else {
        fail("the template is no unit");
    };
    let sets = |set| Set {
        words: knows.then_some(&words_of_pages[..]),
        memory: &memory,
        set,
        in_set: (TABLES + 1) * IN_TABLE,
        in_table: IN_TABLE,
    };
    let find = |cpu: usize, key: &Key, own: &mut Set<'_>| {
        if b.cache.find_by(cpu, key, 0, b.cache.now(), own).is_none() {
            fail("a page is not found");
        }
    };
    let other: Vec<Vec<u64>> = (0..2).map(|n| vec![n as u64 + 1; cold / 8]).collect();
    let turn = |cpu: usize, set: usize, n: usize| {
        b.cache.quiet(cpu);
        // What a program does until the next one's turn: its own memory pushes this out of the CPU's caches.
        let read = other[cpu % 2].iter().step_by(8);
        core::hint::black_box(read.fold(0_u64, |all, word| all.wrapping_add(*word)));
        let begin = Instant::now();
        let _: Moment = b
            .cache
            .forget(Some(cpu), SpaceId(0)..=SpaceId::GLOBAL, 0..=u64::MAX);
        let forgot = begin.elapsed();
        let own = &mut sets(set);
        find(cpu, &key(set, n % TABLES / 2 * 2, 0), own);
        let begin = Instant::now();
        b.cache.give_back_taken(cpu, own);
        (forgot, begin.elapsed())
    };
    for set in 0..SETS {
        for table in (0..TABLES).filter(|&table| has(set, table)) {
            for page in 0..PAGES_IN_RUN {
                let key = key(set, table, page);
                if let Err(error) = b.cache.place(key, b.cache.now(), None, &image, &b.at) {
                    fail(&format!("table {table}: {error:?}"));
                }
            }
        }
    }
    for cpu in 0..CPUS {
        for set in 0..SETS {
            turn(cpu, set, 0);
            for table in (0..TABLES).filter(|&table| has(set, table)) {
                (0..PAGES_IN_RUN)
                    .for_each(|page| find(cpu, &key(set, table, page), &mut sets(set)));
            }
        }
    }
    let before = b.cache.tally().given_back;
    let mut all = 0;
    for threads in [1, 2] {
        let ready = AtomicUsize::new(0);
        let mut times = std::thread::scope(|scope| {
            let (turn, ready) = (&turn, &ready);
            let each = (0..threads).map(|cpu| {
                scope.spawn(move || {
                    ready.fetch_add(1, Ordering::SeqCst);
                    while ready.load(Ordering::SeqCst) < threads {
                        core::hint::spin_loop();
                    }
                    let turns = (0..TURNS).map(|n| turn(cpu, n % 2, cpu + n));
                    turns.collect::<Vec<_>>()
                })
            });
            let each: Vec<_> = each.collect();
            let mut times = [const { Vec::new() }; 2];
            for (forgot, back) in each
                .into_iter()
                .flat_map(|one| one.join().unwrap_or_default())
            {
                times[0].push(forgot.as_nanos() as f64);
                times[1].push(back.as_nanos() as f64);
            }
            times
        });
        all += threads * TURNS;
        print_row(
            &format!("two libraries by turns, {threads} vCPUs: the TLBI"),
            &mut times[0],
        );
        print_row("  and the way back", &mut times[1]);
    }
    let now = b.cache.tally().given_back;
    let each = [1, 2].map(|n| (now[n] - before[n]) as f64 / all as f64);
    println!(
        "  runs that came back each time: {:.1}, of other tables: {:.1}",
        each[0], each[1]
    );
}

/// The tables of a program with one of several sets of libraries, in memory as a walk meets them.
struct Set<'a> {
    /// For each 4 KiB of it a word that is another one once somebody has written there, if anybody knows.
    words: Option<&'a [AtomicU64]>,
    memory: &'a [AtomicUsize],
    set: usize,
    /// Words of a set, the first ones of which say where its tables are, and of a table.
    in_set: usize,
    in_table: usize,
}

impl Set<'_> {
    /// Its table for an address, by the place of the table's first word.
    fn table(&self, va: u64) -> usize {
        let table = ((va - LIBRARIES) >> 25) as usize;
        let above = self.set * self.in_set;
        core::hint::black_box(self.memory[above + table].load(Ordering::Relaxed));
        above + (table + 1) * self.in_table
    }

    fn entry(&self, table: usize, at: u16) -> u64 {
        self.memory[table + usize::from(at)].load(Ordering::Relaxed) as u64
    }
}

impl Walks for Set<'_> {
    fn look(&mut self, pages: &mut [Asked]) {
        for page in pages {
            let va = page.key.va_page;
            let (table, at) = (self.table(va), (va >> 14) as u16 & 0x7ff);
            let says = self.entry(table, at);
            let is_its = page.key.frame >> 32 == 0x8 + self.set as u64;
            page.found = is_its.then_some(Mapping {
                global: true,
                ..Mapping::PAGE
            });
            page.entry = is_its.then_some(Said {
                table: table as u64,
                means: 0,
                at,
                says,
            });
        }
    }

    fn compare(&mut self, looks: &mut [Look]) {
        for Look { says, is_same } in looks {
            *is_same = says.tables.iter().try_fold(true, |all, its| {
                let table = self.table(its.va);
                let word = |at: u16| {
                    let page = (table + usize::from(at)) / 512;
                    self.words.map(|words| words[page].load(Ordering::Acquire))
                };
                (table as u64 == its.table)
                    .then(|| all & its.is_same(word, |at| Some(self.entry(table, at))))
            });
        }
    }
}

fn print_row(name: &str, times: &mut [f64]) {
    print!("{name:<44}");
    print_times(times);
    println!();
}

/// How long another vCPU waited for a call in the worst case, in ns, while `run` ran.
fn longest_wait(b: &Bench, run: impl FnOnce()) -> f64 {
    let (started, done) = (AtomicBool::new(false), AtomicBool::new(false));
    std::thread::scope(|scope| {
        let other = scope.spawn(|| {
            let mut longest = Duration::ZERO;
            while !done.load(Ordering::Relaxed) {
                let start = Instant::now();
                b.table(Ctx(0));
                longest = longest.max(start.elapsed());
                started.store(true, Ordering::Relaxed);
            }
            longest.as_nanos() as f64
        });
        while !started.load(Ordering::Relaxed) {
            core::hint::spin_loop();
        }
        run();
        done.store(true, Ordering::Relaxed);
        other.join().unwrap_or(f64::NAN)
    })
}

/// A store that stays full, as a small machine's on a desktop: four vCPUs run through more code than it holds, by links where
/// there are any and as the runtime would where there are none, and place what is gone. Prints what one waited for that.
fn full_store() {
    const CPUS: usize = 4;
    const FOR: Duration = Duration::from_secs(3);
    /// Units there are, and how many fit.
    const ALL: usize = KERNEL_PAGES * UNITS_IN_PAGE;
    const FIT: usize = ALL / 2;
    let (stub, [user, kernel, user_tables, kernel_tables]) = areas([4, 80, 1, 16]);
    let (user, kernel) = (
        Level {
            code: user,
            tables: user_tables,
        },
        Level {
            code: kernel,
            tables: kernel_tables,
        },
    );
    let b = Bench {
        cache: Cache::new_for(
            user,
            kernel,
            CPUS,
            TABLE_ENTRIES,
            Waits {
                name: || Waits::ANYBODY,
                pause: |_| std::thread::yield_now(),
                ..Waits::SPINNING
            },
        )
        .taking(FIT * 1250),
        at: At(stub),
    };
    // What a vCPU waits for that needs room: the others leave their units, as if interrupted.
    let asked = AtomicBool::new(false);
    let begin = Instant::now();
    let results: Vec<_> = std::thread::scope(|scope| {
        let one = |cpu: usize| {
            let (b, asked) = (&b, &asked);
            move || {
                let mut template = template();
                let mut stats = Stats::default();
                b.cache.quiet(cpu);
                let Some(table) = b.cache.table(Ctx::EL1) else {
                    fail("no room for a table")
                };
                let mut seen = b.cache.now();
                let mut random = mix(cpu);
                // The unit it is in and its code; none, if it comes from elsewhere.
                let (mut unit, mut host) = (mix(cpu) % ALL, None::<u64>);
                loop {
                    random = mix(random);
                    // Now and then to code that is seldom run, and mostly by one of the two exits.
                    let by = match random % 256 {
                        0..=1 => None,
                        n => Some(n % 2),
                    };
                    let to = by.map_or(random / 256 % ALL, |by| targets(unit)[by]);
                    stats.jumps += 1;
                    let mut left_by = None;
                    if let (Some(by), Some(host_now), false) =
                        (by, host, asked.load(Ordering::Relaxed))
                    {
                        let at = host_now + (CODE - [13, 5][by] + 1) as u64;
                        let its_stub = host_now + (CODE + by * EXIT_STUB) as u64;
                        // SAFETY: the unit stays until this vCPU is quiet, and its displacement is written in one store.
                        let distance = unsafe { &*(at as *const std::sync::atomic::AtomicI32) };
                        let next =
                            (at + 4).wrapping_add_signed(distance.load(Ordering::Acquire).into());
                        if next != its_stub {
                            (unit, host) = (to, Some(next));
                            continue;
                        }
                        left_by = Some(ExitId(its_stub + 5));
                    }
                    if begin.elapsed() > FOR {
                        b.cache.away(cpu);
                        return stats;
                    }
                    let start = Instant::now();
                    let next = b.by_hand(
                        cpu,
                        &mut seen,
                        left_by,
                        to,
                        table,
                        asked,
                        &mut template,
                        &mut stats,
                    );
                    let took = start.elapsed();
                    stats.stubs += 1;
                    stats.took += took;
                    stats.longest = stats.longest.max(took);
                    (unit, host) = (to, Some(next));
                }
            }
        };
        let threads: Vec<_> = (0..CPUS).map(|cpu| scope.spawn(one(cpu))).collect();
        threads
            .into_iter()
            .filter_map(|thread| thread.join().ok())
            .collect()
    });
    let all = results.iter().fold(Stats::default(), |a, b| Stats {
        jumps: a.jumps + b.jumps,
        stubs: a.stubs + b.stubs,
        places: a.places + b.places,
        linked: a.linked + b.linked,
        lost: a.lost + b.lost,
        full: a.full + b.full,
        took: a.took + b.took,
        longest: a.longest.max(b.longest),
    });
    let tally = b.cache.tally();
    println!(
        "a full store, 4 vCPUs: {:.1} million jumps, of 1,000 of them {:.1} by hand, {:.0} ns each, the longest {:.2} ms; {} units placed, {} linked, {} exits forgotten, {} times full; {} units left, {} gone",
        all.jumps as f64 / 1e6,
        all.stubs as f64 * 1e3 / all.jumps as f64,
        all.took.as_nanos() as f64 / all.stubs as f64,
        all.longest.as_secs_f64() * 1e3,
        all.places,
        all.linked,
        all.lost,
        all.full,
        tally.units,
        tally.gone_for_notes,
    );
}

#[derive(Default)]
struct Stats {
    jumps: usize,
    stubs: usize,
    places: usize,
    linked: usize,
    lost: usize,
    full: usize,
    took: Duration,
    longest: Duration,
}

impl Bench {
    /// What the runtime does for a jump to `unit`: gives its code.
    #[expect(clippy::too_many_arguments, reason = "the state of a vCPU")]
    fn by_hand(
        &self,
        cpu: usize,
        seen: &mut Moment,
        exit: Option<ExitId>,
        unit: usize,
        table: Table,
        asked: &AtomicBool,
        template: &mut Unit,
        stats: &mut Stats,
    ) -> u64 {
        let (page, word) = position(unit);
        let (key, pc) = (key(page), pc(unit));
        let mut exit = exit;
        // As the runtime does first.
        let known = if let Some(exit) = exit {
            // SAFETY: the vCPU has been quiet last before it came to the unit that it left by this exit.
            unsafe { self.cache.follow(cpu, exit) }.and_then(|(_, found)| found)
        } else if let Some(host) = self.cache.look_up(table, pc) {
            return host;
        } else {
            // SAFETY: the same.
            unsafe { self.cache.follow_in(cpu, table, pc) }
        };
        if let Some(found) = known {
            stats.linked += 1;
            return found.host;
        }
        let mut tries = 0;
        loop {
            let now = self.cache.now();
            if *seen != now {
                self.cache.quiet(cpu);
                *seen = now;
                stats.lost += usize::from(exit.take().is_some());
            }
            if exit.is_none()
                && let Some(host) = self.cache.look_up(table, pc)
            {
                return host;
            }
            let since = self.cache.now();
            if let Some(found) = self.cache.find(cpu, &key, word, since, look(0)) {
                match exit {
                    Some(exit) => stats.linked += usize::from(self.cache.link(exit, found)),
                    None => _ = self.cache.enter(table, found),
                }
                return found.host;
            }
            become_unit(template, unit);
            let Ok(image) = Image::new(template, &COPY) else {
                fail("the template is no unit");
            };
            match self.cache.place(key, since, None, &image, &self.at) {
                Ok(_) => stats.places += 1,
                Err(PlaceError::Overtaken | PlaceError::Later) => {}
                Err(PlaceError::Full(len)) => {
                    stats.full += 1;
                    let moment = self.cache.make_room(&key, len, tries, &mut || false);
                    tries += 1;
                    while !self.cache.passed(moment) {
                        asked.store(true, Ordering::Relaxed);
                        self.cache.quiet(cpu);
                        std::thread::yield_now();
                    }
                    asked.store(false, Ordering::Relaxed);
                }
                Err(error) => fail(&format!("unit {unit}: {error:?}")),
            }
        }
    }
}

/// What the units for the file and those at hand cost each vCPU that makes one: it asks for it in vain, and so hears where else the
/// page is entered, and adds it.
fn kept() {
    struct Nowhere;
    impl File for Nowhere {
        fn size(&self) -> usize {
            0
        }
        fn read(&self, _: usize, _: &mut [u8]) -> bool {
            false
        }
    }
    impl Sink for Nowhere {
        fn ready(&self) -> bool {
            true
        }
        fn hand(&self, _: Vec<Act>) {}
    }
    const EACH: usize = PAGES * 25;
    let identity = Identity {
        units: 1,
        settings: 1,
        cpu: 0,
        guest: 0,
    };
    for threads in THREADS {
        let kept = Kept::open(&Nowhere, identity, Room::of(1 << 30));
        let one = |thread: usize| {
            let (mut template, mut words, mut took) = (template(), Words::NONE, [0.0; 2]);
            for n in (thread..EACH).step_by(threads) {
                let unit = nth(n);
                let (page, word) = position(unit);
                let (digest, ctx) = (PageDigest(mix(page) as u64), key(page).ctx);
                become_unit(&mut template, unit);
                let Ok(image) = Image::new(&template, &COPY) else {
                    fail("the template is no unit");
                };
                let mut last = Instant::now();
                let mut step = |to: usize| {
                    let now = Instant::now();
                    took[to] += (now - last).as_nanos() as f64;
                    last = now;
                };
                let found = kept.unit_or_known(digest, ctx, word, &COPY, &mut words);
                if found.is_some() {
                    fail("a unit is there before it was made");
                }
                step(0);
                kept.add(digest, ctx, word, &image);
                step(1);
            }
            took
        };
        let all: Vec<[f64; 2]> = std::thread::scope(|scope| {
            let one = &one;
            let threads: Vec<_> = (0..threads).map(|n| scope.spawn(move || one(n))).collect();
            threads
                .into_iter()
                .filter_map(|it| it.join().ok())
                .collect()
        });
        let [unit, add] =
            [0, 1].map(|step| all.iter().map(|its| its[step]).sum::<f64>() / EACH as f64);
        println!("{threads} threads, for the file: unit {unit:.0}, add {add:.0} ns");
    }
}
