//! What a page of code costs that a start finds in the translation file: `cargo timed -p cache --bench pages`, some
//! seconds. By one vCPU alone, by four at once, which wait for each other where the cache or the units at hand have one lock, and by
//! four that have nothing in common, to see how much of the difference is the CPU's.
//!
//! The file is of macOS's proportions after a start to its desktop: 21 units in a page, in three records, as they were made at three
//! times. A vCPU does for each page what `runtime` does: it asks the cache in vain, asks the file, places what that has, and so on for
//! each unit of the page. A little later it goes where the units' two jumps lead for the first time, one in the page and one to any
//! other, which may not be there yet. The copy of the page and the walk to it are left out.
//!
//! What is printed is the mean time of a vCPU for a page. Pages are left out that took over [`TAKEN`]: there the host gave the CPU to
//! somebody else, this one's or that of who had a lock.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ops::Range;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Barrier, Mutex};
use std::time::{Duration, Instant};

use cache::store::{Act, File, Identity, InMemory, Kept, PageDigest, Room, Sink};
use cache::{
    Addresses, Area, Asked, Cache, ExitId, Found, Gates, Image, Key, Level, MARKS, Mapping,
    MarkSet, Moment, PAGE,
};
use unit::{Ctx, EntryPoint, Exit, FlagsAt, JMP, MapId, Reloc, Row, Stub, Unit};

const PAGES: usize = 9_600;
const UNITS: usize = 21;
const RECORDS: usize = 3;
/// Between two units of a page, and those that one is made from.
const APART: u32 = 128;
const WORDS: u32 = 46;
const CODE: usize = 440;
/// Where the jumps are.
const JUMPS: [usize; 2] = [CODE - 13, CODE - 5];
/// So many pages are placed before the first jumps of their units.
const AT_ONCE: usize = 16;
const TAKEN: Duration = Duration::from_micros(500);
/// The part of the machine's memory that the monitor gives to what is kept.
const ROOM: Room = Room::of(256 << 20);
const IDENTITY: Identity = Identity {
    units: 1,
    settings: 1,
    cpu: 0,
    guest: 0,
};
static WORDS_OF_PAGE: [u32; 4096] = [0; 4096];

/// A file in memory, which stays as it is and has no lock. Behind these bytes it has zeros.
struct Disk(Vec<u8>);

const SIZE: usize = 1 << 30;

impl File for Disk {
    fn size(&self) -> usize {
        SIZE
    }
    fn read(&self, at: usize, to: &mut [u8]) -> bool {
        match self.0.get(at..at + to.len()) {
            Some(from) => to.copy_from_slice(from),
            None => to.fill(0),
        }
        at + to.len() <= SIZE
    }
}

impl Sink for Disk {
    fn ready(&self) -> bool {
        true
    }
    fn hand(&self, _: Vec<Act>) {}
}

/// As the monitor's memory: there from the start, in blocks of a few sizes, and one lock for each size. The memory that an operating
/// system gives a program costs it a fault for each new page, which would be a third of what is timed here.
struct Heap;

/// What there is for blocks of one size.
struct Blocks {
    /// The last one that came back, where the address of the one before is. Or 0.
    free: usize,
    new: Range<usize>,
}

const POOL: usize = 512 << 20;
/// Larger ones are the system's.
const LARGEST: usize = 1 << 16;
static NEXT: AtomicUsize = AtomicUsize::new(0);
static END: AtomicUsize = AtomicUsize::new(0);
static BLOCKS: [Mutex<Blocks>; LARGEST.ilog2() as usize + 1] =
    [const { Mutex::new(Blocks { free: 0, new: 0..0 }) }; LARGEST.ilog2() as usize + 1];

fn fill_pool() {
    let layout = Layout::from_size_align(POOL, LARGEST).unwrap_or_else(|_| fail("no such pool"));
    // SAFETY: it has a length.
    let pool = unsafe { System.alloc(layout) };
    if pool.is_null() {
        fail("no memory for the pool");
    }
    // SAFETY: it is as long, and nobody else's.
    unsafe { pool.write_bytes(1, POOL) };
    END.store(pool as usize + POOL, Ordering::Relaxed);
    NEXT.store(pool as usize, Ordering::Release);
}

/// The size of a block, as a power of two. `None`: it is the system's.
fn size(layout: Layout) -> Option<usize> {
    let size = layout.size().max(layout.align()).max(16);
    (size <= LARGEST).then(|| size.next_power_of_two().ilog2() as usize)
}

// SAFETY: a block is somebody's from when it is taken off a list, or is new, until it is put on one.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if let Some(size) = size(layout)
            && NEXT.load(Ordering::Acquire) != 0
            && let Ok(mut blocks) = BLOCKS[size].lock()
        {
            if blocks.free != 0 {
                let block = blocks.free as *mut usize;
                // SAFETY: `dealloc` wrote that there.
                blocks.free = unsafe { block.read() };
                return block.cast();
            }
            if blocks.new.is_empty() {
                let at = NEXT.fetch_add(LARGEST, Ordering::Relaxed);
                if at < END.load(Ordering::Relaxed) {
                    blocks.new = at..at + LARGEST;
                }
            }
            if !blocks.new.is_empty() {
                let at = blocks.new.start;
                blocks.new.start += 1 << size;
                return at as *mut u8;
            }
        }
        // SAFETY: the caller's word.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        let end = END.load(Ordering::Relaxed);
        if let Some(size) = size(layout)
            && (end.saturating_sub(POOL)..end).contains(&(at as usize))
            && let Ok(mut blocks) = BLOCKS[size].lock()
        {
            // SAFETY: it is a block of the pool, of 16 bytes at least, and nobody's now.
            unsafe { at.cast::<usize>().write(blocks.free) };
            blocks.free = at as usize;
            return;
        }
        // SAFETY: the caller's word, and it is no block of the pool.
        unsafe { System.dealloc(at, layout) };
    }
}

#[global_allocator]
static HEAP: Heap = Heap;

fn fail(what: &str) -> ! {
    eprintln!("pages bench: {what}");
    std::process::exit(1)
}

/// Spreads `n` over all of `u64`.
fn mix(n: usize) -> u64 {
    let n = (n as u64).wrapping_add(0x9e37_79b9_7f4a_7c15);
    let n = (n ^ n >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    (n ^ n >> 27).wrapping_mul(0x94d0_49bb_1331_11eb)
}

/// All in one shared region, as most of macOS's are.
fn key(page: usize) -> Key {
    Key {
        frame: 0x8_0000_0000 + (page * 7919 % PAGES) as u64 * PAGE,
        va_page: 0x1_8000_0000 + page as u64 * PAGE,
        ctx: Ctx(0),
    }
}

fn digest(page: usize) -> PageDigest {
    PageDigest(mix(page))
}

/// The unit goes to the next of its page, and to one of another page.
fn unit(page: usize, n: usize) -> Image {
    let word = n as u32 * APART;
    let mut code = vec![0x90; CODE];
    for at in JUMPS {
        code[at] = JMP;
    }
    let other = (mix(page * UNITS + n) % PAGES as u64) as usize;
    let targets = [
        (n as i64 + 1) % UNITS as i64 * i64::from(APART) * 4,
        key(other).va_page.wrapping_sub(key(page).va_page) as i64,
    ];
    let row = |n: u32| Row {
        host: n * 9,
        word: word + n,
        len: 1,
        flags: FlagsAt::Saved,
        map: MapId::PLAN,
        commit: 1,
        enter: true,
    };
    let unit = Unit {
        code,
        used: core::iter::once(word..word + WORDS).collect(),
        entries: vec![EntryPoint { word, host: 0 }],
        side: (0..WORDS).map(row).collect(),
        exits: JUMPS
            .into_iter()
            .zip(targets)
            .map(|(host, target)| Exit {
                host: host as u32,
                target,
            })
            .collect(),
        relocs: vec![
            Reloc::GuestPc { at: 16, add: 8 },
            Reloc::Stub {
                at: 40,
                id: Stub::Lookup,
            },
        ],
        ..Unit::default()
    };
    Image::new(&unit, &WORDS_OF_PAGE).unwrap_or_else(|_| fail("the unit is none"))
}

fn file() -> Disk {
    let disk = InMemory::new(SIZE);
    for record in 0..RECORDS {
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        for page in 0..PAGES {
            for n in (record..UNITS).step_by(RECORDS) {
                kept.add(digest(page), Ctx(0), n as u32 * APART, &unit(page, n));
            }
        }
        while !kept.save() {}
    }
    Disk(disk.bytes())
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

/// Areas of these lengths side by side, so that one stub is in reach of all, and where they are.
fn areas<const N: usize>(megabytes: [usize; N]) -> (u64, [Area; N]) {
    #[repr(align(16384))]
    #[derive(Clone, Copy)]
    #[expect(dead_code, reason = "it is read by address")]
    struct Chunk([u8; 16384]);
    let chunks = megabytes.iter().sum::<usize>() << 6;
    // Not zeros, so that the memory is there before anything is timed.
    let mut rest = Vec::leak(vec![Chunk([0x90; 16384]); chunks]);
    let start = rest.as_ptr() as u64;
    let areas = megabytes.map(|megabytes| {
        let (these, others) = std::mem::take(&mut rest).split_at_mut(megabytes << 6);
        rest = others;
        let write = NonNull::from(these).cast::<u8>();
        // SAFETY: leaked, so it lives for ever, and only the cache writes it.
        unsafe { Area::new(write, write.as_ptr() as u64, megabytes << 20) }
            .unwrap_or_else(|| fail("the area is refused"))
    });
    (start, areas)
}

/// For each vCPU what it has found.
fn marks(cpus: usize) -> Box<[&'static MarkSet]> {
    let set = |_| {
        let set = Vec::leak((0..MARKS).map(|_| AtomicU8::new(0)).collect());
        <&MarkSet>::try_from(&*set).unwrap_or_else(|_| fail("the marks are refused"))
    };
    (0..cpus).map(set).collect()
}

/// The tables of all vCPUs lead to all pages.
fn look(pages: &mut [Asked]) {
    for page in pages {
        page.found = Some(Mapping::PAGE);
    }
}

/// Where the jump at `at` goes now.
fn target(at: u64) -> u64 {
    // SAFETY: the bytes behind the jump's first are in a unit that nobody drops.
    let distance = unsafe { ((at + 1) as *const i32).read_unaligned() };
    (at + 5).wrapping_add_signed(distance.into())
}

struct Bench<'a> {
    cache: Cache,
    kept: Kept<'a>,
    at: At,
}

impl Bench<'_> {
    /// As the runtime does for a jump that finds nothing.
    fn come(&self, cpu: usize, page: usize, n: usize) -> Found {
        let (key, word) = (key(page), n as u32 * APART);
        let since = self.cache.now();
        let find = || self.cache.find(cpu, &key, word, since, look);
        if let Some(found) = find() {
            return found;
        }
        let is_new = self.cache.is_new(&key);
        let known = self.cache.digest(&key);
        let digest = known.unwrap_or_else(|| {
            std::hint::black_box(PageDigest::of(std::hint::black_box(&WORDS_OF_PAGE)));
            digest(page)
        });
        let unit = self.kept.unit(digest, key.ctx, word, &WORDS_OF_PAGE);
        let unit = unit.unwrap_or_else(|| fail("the file lacks a unit"));
        let placed = self.cache.place(key, since, Some(digest), &unit, &self.at);
        if placed.is_err() {
            fail("a unit has no place");
        }
        if is_new {
            self.place_all((key, since), digest, &unit);
        }
        find().unwrap_or_else(|| fail("a unit is not there"))
    }

    fn place_all(&self, (key, since): (Key, Moment), digest: PageDigest, unit: &Image) {
        let mut all = self.kept.all(digest, key.ctx, Some(unit));
        let mut are_there = false;
        loop {
            let units = all.some(&WORDS_OF_PAGE);
            if units.is_empty() {
                break;
            }
            are_there = true;
            if !self.cache.place_more(key, since, &units, &self.at) {
                return;
            }
        }
        if are_there {
            self.cache.link_page(&key);
        }
    }

    /// The first jumps of a page's units. How many led to one that is there.
    fn jump(&self, cpu: usize, units: &[Found]) -> usize {
        let exits = units
            .iter()
            .flat_map(|unit| JUMPS.map(|jump| unit.host + jump as u64));
        let left = exits.filter_map(|exit| {
            // Behind an exit's code is what the host needs to know it by. A jump that is linked leads elsewhere, and asks for none.
            let to = ExitId(target(exit) + 5);
            // SAFETY: the vCPU is in no unit, and none is dropped here.
            unsafe { self.cache.follow(cpu, to) }
        });
        left.filter(|(_, found)| found.is_some()).count()
    }

    /// Does all of these pages. The times for placing, and for first jumps, and how many jumps led to a unit.
    fn run(&self, cpu: usize, pages: &[usize]) -> ([Vec<Duration>; 2], usize) {
        let (mut took, mut jumps) = ([const { Vec::new() }; 2], 0);
        for pages in pages.chunks(AT_ONCE) {
            self.cache.quiet(cpu);
            let mut units = Vec::with_capacity(UNITS * AT_ONCE);
            for &page in pages {
                let from = Instant::now();
                units.extend((0..UNITS).map(|n| self.come(cpu, page, n)));
                took[0].push(from.elapsed());
            }
            for units in units.chunks(UNITS) {
                let from = Instant::now();
                jumps += self.jump(cpu, units);
                took[1].push(from.elapsed());
            }
        }
        self.cache.away(cpu);
        (took, jumps)
    }

    /// For so many vCPUs.
    fn new(disk: &Disk, vcpus: usize) -> Bench<'_> {
        let (stub, [user, user_tables, kernel, kernel_tables]) = areas([160, 16, 16, 16]);
        let level = |code, tables| Level { code, tables };
        let (user, kernel) = (level(user, user_tables), level(kernel, kernel_tables));
        Bench {
            at: At(stub),
            // As the monitor makes it.
            cache: Cache::new(user, kernel, vcpus, 4096)
                .marking(marks(vcpus))
                .backed(1 << 16),
            kept: Kept::open(disk, IDENTITY, ROOM),
        }
    }
}

fn main() {
    assert!(
        !cache::is_for_tests(),
        "this times the tests' own work: `cargo timed` in place of `cargo bench --profile dist`"
    );
    fill_pool();
    let disk = file();
    println!(
        "{PAGES} pages of {UNITS} units in {RECORDS} records, {} bytes a unit",
        disk.0.len() / (PAGES * UNITS)
    );
    println!("us of a vCPU for a page:  to place  first jumps  together");
    for (name, caches, vcpus) in [
        ("one alone", 1, 1),
        ("four together", 1, 4),
        ("four apart", 4, 1),
    ] {
        let benches: Vec<Bench> = (0..caches).map(|_| Bench::new(&disk, vcpus)).collect();
        let threads = caches * vcpus;
        let begin = Barrier::new(threads);
        let all: Vec<_> = std::thread::scope(|scope| {
            let run = |n: usize| {
                let (b, begin) = (&benches[n % caches], &begin);
                let pages = (0..PAGES).map(|n| n * 7 % PAGES).skip(n).step_by(threads);
                let pages: Vec<usize> = pages.collect();
                move || {
                    begin.wait();
                    b.run(n / caches, &pages)
                }
            };
            let threads: Vec<_> = (0..threads).map(|n| scope.spawn(run(n))).collect();
            let all = threads.into_iter().map(|thread| thread.join());
            all.map(|its| its.unwrap_or_else(|_| fail("a panic")))
                .collect()
        });
        let means = [0, 1].map(|part| {
            let its = all.iter().flat_map(|(took, _)| &took[part]);
            let its: Vec<&Duration> = its.filter(|&&took| took <= TAKEN).collect();
            let sum = its.iter().copied().sum::<Duration>().as_secs_f64();
            (sum / its.len() as f64 * 1e6, PAGES - its.len())
        });
        let [(place, left_out), (jump, _)] = means;
        let jumps = all.iter().map(|(_, jumps)| jumps).sum::<usize>() as f64 / PAGES as f64;
        println!(
            "{name:24} {place:9.1} {jump:12.1} {:9.1}   {jumps:.1} jumps led to a unit, {left_out} pages left out",
            place + jump
        );
    }
}
