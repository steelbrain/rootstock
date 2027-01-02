//! What a translation file costs that is full, or long. `cargo bench -p cache --bench table --profile dist` runs one of these:
//!
//! - As it is: a file of `TABLE_GIB` (1) GiB that was filled long ago. What a page costs that goes there, one that the file doesn't have,
//!   and one that it has; and what the next start costs, before the first unit. The file is one in memory that keeps only a part of
//!   the code: a record takes 7 KiB.
//! - `TABLE_CASE=full`: what goes from a file of 1 GiB when far more is made than it has room for, and how long a vCPU is away for it.
//! - `TABLE_CASE=login`: a login with a file that other starts have written: each page has six records there, one of each start, and three
//!   units of it are asked for, with so many others in between that the page is no longer at hand mostly.
//! - `TABLE_CASE=start`: how much of a file of 1 GiB a start of macOS reads, as many pages as it has, and what for. Three starts have written it. Each page
//!   is asked for in about the order of the first one, and twice more, for other units, at any time.
//! - `TABLE_CASE=first`: how much of the file that it writes the first start of macOS reads again, as each page gets its units a few at a time.
//!   An eighth of such a start, with an eighth of the room.
//! - `TABLE_CASE=notes`: how often what is known of a page is read again, when somebody goes over all pages again and again: each is asked for
//!   when it gets its stops, and once more when 8,000 others had theirs.
//! - `TABLE_CASE=cold`: three logins, one behind the other, with a file of `TABLE_GIB` (1) GiB of which it has four fifths. Each wants 61,000 pages within
//!   a minute, four beside each other and then others, from all over it, and all of them twice. First what a look costs when the host has the
//!   file in its memory, and how often a block of the table is read, by how much of the table may be at hand. Then with nothing of the file in
//!   the host's memory: the disk gives 500 MB a second, and the host reads 4 GiB ahead at most. How many units come late, and for how many of
//!   those that is the table's fault.
//! - `TABLE_FILE=PATH`: the same as the first with a real file, which is made there and removed again, and what a start and a page cost
//!   when the host has nothing of it in memory. It is written at 50 MB a second.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use cache::store::{
    ALIGN, Act, Begins, Fetched, File, Host, Identity, Kept, MAGIC, PageDigest, Part, Profile,
    Room, Sink,
};
use cache::{Image, Waits};
use unit::{Ctx, EntryPoint, FlagsAt, MapId, Row, Unit, Words};

const ROOM: Room = Room::of(256 << 20);
const IDENTITY: Identity = Identity {
    units: 1,
    settings: 1,
    cpu: 0,
    guest: 0,
};
const CODE: usize = 6_000;
const WORDS: u32 = 300;
/// What a page takes in the file, or a little less.
const RECORD: usize = 6_500;
static PAGE: [u32; 4096] = [0; 4096];

/// Blocks that hold one byte alone take no memory: the code is all the same.
#[derive(Default)]
struct Sparse {
    size: usize,
    /// It has the code of one batch in so many. 0: of all of them, [packed](Packed). None may take the place of an older one then.
    has: usize,
    /// It takes so many bytes a microsecond, or any number.
    speed: u64,
    /// Until then it is not done with what it was given last.
    busy: Mutex<Option<Instant>>,
    blocks: Mutex<HashMap<usize, Box<[u8; ALIGN]>>>,
    packed: Mutex<Packed>,
    reads: AtomicU64,
    /// Of `reads`, those of less than a block: the table is read by the block.
    records: AtomicU64,
    written: AtomicU64,
}

const NOP: u8 = 0x90;

/// Batches whose units all have the same code: they differ in little but the pages' digests and the sums.
#[derive(Default)]
struct Packed {
    whole: Vec<Vec<u8>>,
    /// By the block where it begins: its length, the one of `whole` that it is like, and what is different.
    batches: BTreeMap<usize, (usize, usize, Vec<Piece>)>,
}

/// So many bytes, and which of a batch they are.
type Piece = (u32, [u8; 32]);

impl Packed {
    fn put(&mut self, at: usize, bytes: &[u8]) {
        let differs = |whole: &Vec<u8>| -> Vec<Piece> {
            let pairs = bytes.as_chunks().0.iter().zip(whole.as_chunks().0);
            let other = (0..).zip(pairs).filter(|(_, (its, whole))| its != whole);
            other.map(|(n, (its, _))| (n, *its)).collect()
        };
        for (n, whole) in self.whole.iter().enumerate() {
            // The first records of one that is like it are enough to see it.
            let some = bytes.len().min(1 << 16);
            let is_like = whole.len() >= bytes.len()
                && (bytes[..some].as_chunks::<32>().0.iter())
                    .zip(whole.as_chunks().0)
                    .filter(|(its, whole)| its != whole)
                    .count()
                    < some / 32 / 4;
            if is_like {
                self.batches.insert(at, (bytes.len(), n, differs(whole)));
                return;
            }
        }
        self.whole.push(bytes.to_vec());
        self.batches
            .insert(at, (bytes.len(), self.whole.len() - 1, Vec::new()));
    }

    fn block(&self, at: usize) -> Option<[u8; ALIGN]> {
        let (first, (len, whole, other)) = self.batches.range(..=at).next_back()?;
        let from = (at - first) * ALIGN;
        let mut block = [0; ALIGN];
        block.copy_from_slice(self.whole[*whole][..*len].get(from..from + ALIGN)?);
        let each = 32;
        let its = other.partition_point(|(n, _)| (*n as usize) < from / each);
        for (n, bytes) in &other[its..] {
            let at = *n as usize * each - from;
            if at >= ALIGN {
                break;
            }
            block[at..at + each].copy_from_slice(bytes);
        }
        Some(block)
    }
}

impl File for Sparse {
    fn size(&self) -> usize {
        self.size
    }

    fn read(&self, at: usize, to: &mut [u8]) -> bool {
        self.reads.fetch_add(1, Relaxed);
        self.records.fetch_add((to.len() < ALIGN).into(), Relaxed);
        let blocks = self.blocks.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut at, mut to) = (at, to);
        while !to.is_empty() {
            let from = at % ALIGN;
            let (now, rest) = to.split_at_mut((ALIGN - from).min(to.len()));
            match blocks.get(&(at / ALIGN)) {
                Some(block) => now.copy_from_slice(&block[from..from + now.len()]),
                None => {
                    let packed = self.packed.lock().unwrap_or_else(PoisonError::into_inner);
                    let block = packed.block(at / ALIGN).unwrap_or([0; ALIGN]);
                    now.copy_from_slice(&block[from..from + now.len()]);
                }
            }
            at += now.len();
            to = rest;
        }
        true
    }
}

impl Sink for Sparse {
    fn ready(&self) -> bool {
        let busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        busy.is_none_or(|until| Instant::now() >= until)
    }

    fn hand(&self, acts: Vec<Act>) {
        let bytes = |act: &Act| match act {
            Act::Write { bytes, .. } => bytes.len() as u64,
            _ => 0,
        };
        let took = acts.iter().map(bytes).sum::<u64>().checked_div(self.speed);
        *self.busy.lock().unwrap_or_else(PoisonError::into_inner) =
            took.map(|took| Instant::now() + Duration::from_micros(took));
        let mut blocks = self.blocks.lock().unwrap_or_else(PoisonError::into_inner);
        for act in acts {
            let Act::Write { to, bytes } = act else {
                continue;
            };
            self.written.fetch_add(bytes.len() as u64, Relaxed);
            // Of most batches the index is enough, which is what a full file reads when they leave.
            let is_batch = bytes.starts_with(&MAGIC);
            if is_batch && self.has == 0 {
                let mut packed = self.packed.lock().unwrap_or_else(PoisonError::into_inner);
                packed.put(to / ALIGN, &bytes);
                continue;
            }
            let keep = if is_batch && !(to / ALIGN).is_multiple_of(self.has) {
                1
            } else {
                usize::MAX
            };
            for (n, block) in bytes.as_chunks().0.iter().enumerate() {
                let its = to / ALIGN + n;
                if n < keep {
                    blocks.insert(its, Box::new(*block));
                } else {
                    blocks.remove(&its);
                }
            }
        }
    }
}

fn unit() -> Option<Image> {
    unit_with(CODE, &[0])
}

/// One that is entered at these words.
fn unit_with(code: usize, entries: &[u32]) -> Option<Image> {
    // Of the code: its rest is said to be behind the last word's.
    let each = code as u32 / 500;
    let row = |n: u32| Row {
        host: n * each,
        word: n,
        len: 1,
        flags: FlagsAt::Saved,
        map: MapId::PLAN,
        commit: 1,
        enter: true,
    };
    let entry = |&word: &u32| EntryPoint {
        word,
        host: word * each,
    };
    let unit = Unit {
        code: vec![NOP; code],
        used: core::iter::once(0..WORDS).collect(),
        entries: entries.iter().map(entry).collect(),
        side: (0..WORDS).map(row).collect(),
        ..Unit::default()
    };
    Image::new(&unit, &PAGE).ok()
}

fn page(number: u64) -> PageDigest {
    PageDigest::of(&[number as u32, (number >> 32) as u32])
}

/// A file that counts.
trait Disk: Sink {
    fn reads(&self) -> u64;
    fn written(&self) -> u64;
}

impl Disk for Sparse {
    fn reads(&self) -> u64 {
        self.reads.load(Relaxed)
    }

    fn written(&self) -> u64 {
        self.written.load(Relaxed)
    }
}

/// Microseconds each, and reads.
fn each(disk: &dyn Disk, what: &str, count: u64, mut act: impl FnMut(u64)) {
    let (since, reads) = (Instant::now(), disk.reads());
    (0..count).for_each(&mut act);
    let took = since.elapsed().as_secs_f64() * 1e6 / count as f64;
    let reads = (disk.reads() - reads) as f64 / count as f64;
    println!("{what:44} {took:7.2} us, {reads:5.2} reads");
}

/// Microseconds, of all calls of a kind.
fn spread(what: &str, mut took: Vec<f64>) {
    took.sort_unstable_by(f64::total_cmp);
    let at = |part: f64| took[((took.len() - 1) as f64 * part) as usize];
    let long = took.iter().filter(|took| **took > 1000.0).count();
    println!(
        "{what:44} {:7.2} us half, {:7.1} 99 %, {:7.1} 99.9 %, {:8.1} longest, {long} of {} over 1 ms",
        at(0.5),
        at(0.99),
        at(0.999),
        at(1.0),
        took.len()
    );
}

fn timed<T>(took: &mut Vec<f64>, act: impl FnOnce() -> T) -> T {
    let since = Instant::now();
    let done = act();
    took.push(since.elapsed().as_secs_f64() * 1e6);
    done
}

/// Seconds that this thread has used a CPU, where the host has something else to do as well.
#[cfg(target_os = "linux")]
fn used() -> f64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: it writes the time there.
    let done = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut time) };
    assert_eq!(done, 0);
    time.tv_sec as f64 + time.tv_nsec as f64 / 1e9
}

#[cfg(not(target_os = "linux"))]
fn used() -> f64 {
    0.0
}

/// The same, and what of it the thread had a CPU.
fn timed_twice<T>([took, cpu]: &mut [Vec<f64>; 2], act: impl FnOnce() -> T) -> T {
    let before = used();
    let done = timed(took, act);
    cpu.push((used() - before) * 1e6);
    done
}

fn filled(disk: &dyn Disk, pages: u64, unit: &Image) {
    let kept = Kept::open(disk, IDENTITY, ROOM);
    each(
        disk,
        "a page is made and goes to the file",
        pages,
        |number| {
            assert!(kept.unit(page(number), Ctx(0), 0, &PAGE).is_none());
            kept.add(page(number), Ctx(0), 0, unit);
            kept.rest(number, 1_000);
            kept.rest(number, 1_000);
        },
    );
    while !kept.save() {}
    let lost = kept.tally().lost;
    let written = disk.written() as f64 / pages as f64;
    let gib = disk.size() as f64 / (1_u64 << 30) as f64;
    println!("{gib} GiB, {pages} pages, {written:.0} bytes written for each, {lost} had no room");
}

fn long(gib: usize) -> Result<(), &'static str> {
    let disk = Sparse {
        size: gib << 30,
        has: 8,
        ..Sparse::default()
    };
    // Until it has gone round.
    let pages = (disk.size / RECORD) as u64 * 5 / 4;
    filled(&disk, pages, &unit().ok_or("a unit has a form")?);
    each(&disk, "the next start", 10, |_| {
        drop(Kept::open(&disk, IDENTITY, ROOM));
    });
    let kept = Kept::open(&disk, IDENTITY, ROOM);
    each(
        &disk,
        "a page that the file doesn't have",
        100_000,
        |number| {
            assert!(kept.unit(page(pages + number), Ctx(0), 0, &PAGE).is_none());
        },
    );
    let mut found = 0;
    each(&disk, "a page that it has, or had", 100_000, |number| {
        let its = page(pages - 1 - number * (pages * 3 / 4 / 100_000));
        found += u32::from(kept.unit(its, Ctx(0), 0, &PAGE).is_some());
    });
    println!("{found} of 100000 found: the code of one batch in eight is there");
    Ok(())
}

/// As counted in a login of macOS: six reads of the file for each unit that was asked for, before a row said which words a record is for.
fn login() -> Result<(), &'static str> {
    const PAGES: u64 = 20_000;
    const STARTS: u32 = 6;
    const LOOKS: u64 = 60_000;
    let disk = Sparse {
        size: 1 << 30,
        has: 1,
        ..Sparse::default()
    };
    let room = Room::of(ROOM.at_hand / 2);
    let entries = |start: u32| [0, 13, 26, 39].map(|word| start * 50 + word);
    for start in 0..STARTS {
        let unit = unit_with(CODE / 4, &entries(start)).ok_or("a unit has a form")?;
        let kept = Kept::open(&disk, IDENTITY, room);
        for number in 0..PAGES {
            assert!(kept.unit(page(number), Ctx(0), start * 50, &PAGE).is_none());
            kept.add(page(number), Ctx(0), start * 50, &unit);
            while !kept.rest(number, 1_000) && !disk.ready() {}
        }
        while !kept.save() {}
        assert_eq!(kept.tally().lost, 0);
    }
    let kept = Kept::open(&disk, IDENTITY, room);
    let used = used();
    let mut missing = 0;
    each(&disk, "a unit is asked for", LOOKS, |number| {
        let random = page(number).0;
        let word = entries(random as u32 % STARTS)[(random >> 32) as usize % 4];
        let its = page((random >> 8) % PAGES);
        missing += u32::from(kept.unit(its, Ctx(0), word, &PAGE).is_none());
    });
    let used = (self::used() - used) * 1e6 / LOOKS as f64;
    println!(
        "{used:.2} us of it on a CPU; a page was read {} times; {missing} were not there",
        kept.tally().pages
    );
    Ok(())
}

/// A host that has the file in memory.
struct Quick<'a>(&'a Sparse);

impl Host for Quick<'_> {
    fn size(&self) -> usize {
        self.0.size
    }

    fn fetch(&self, parts: &mut [Part]) -> bool {
        self.0.look(parts);
        true
    }

    fn pause(&self, _: u64) {}

    fn now(&self) -> u64 {
        0
    }

    fn hand(&self, acts: Vec<Act>) {
        self.0.hand(acts);
    }

    fn ready(&self) -> bool {
        self.0.ready()
    }

    fn took(&self) -> bool {
        true
    }

    fn room(&self) -> bool {
        true
    }
}

/// A host whose memory has nothing of the file at first, and a time that goes on only as somebody says. What is read ahead comes at the disk's
/// speed, and what somebody looks for comes beside that.
struct Cold<'a> {
    disk: &'a Sparse,
    now: AtomicU64,
    has: Mutex<Memory>,
}

struct Memory {
    /// When each block is there.
    blocks: Vec<u64>,
    /// When the disk has done what it is to read ahead, in microseconds, and how many bytes that is, in how many runs.
    until: f64,
    read: usize,
    runs: usize,
    /// Whether somebody looked for something that wasn't there since this was last asked, and whether for a block of the table.
    is_late: [bool; 2],
}

impl Cold<'_> {
    const MOST: usize = 4 << 30;
    const SPEED: f64 = 500.0;
    /// For each run of blocks.
    const SEEK: f64 = 25.0;
    /// For what somebody looks for: longer than a vCPU waits, as on a disk that has other work.
    const LOOK: u64 = 400;

    fn new(disk: &Sparse) -> Cold<'_> {
        Cold {
            disk,
            now: AtomicU64::new(0),
            has: Mutex::new(Memory {
                blocks: vec![u64::MAX; disk.size / ALIGN],
                until: 0.0,
                read: 0,
                runs: 0,
                is_late: [false; 2],
            }),
        }
    }

    fn has(&self) -> std::sync::MutexGuard<'_, Memory> {
        self.has.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Host for Cold<'_> {
    fn size(&self) -> usize {
        self.disk.size
    }

    fn fetch(&self, parts: &mut [Part]) -> bool {
        let now = self.now();
        let mut has = self.has();
        for part in parts.iter_mut().filter(|part| part.is_late()) {
            let its = part.at / ALIGN..(part.at + part.bytes.len()).div_ceil(ALIGN);
            // A record begins anywhere.
            let is_table = part.at.is_multiple_of(ALIGN) && part.bytes.len().is_multiple_of(ALIGN);
            if has.blocks[its.clone()].iter().all(|at| *at <= now) {
                self.disk.look(core::slice::from_mut(part));
                continue;
            }
            has.is_late = [true, has.is_late[1] || is_table];
            for at in &mut has.blocks[its] {
                *at = (*at).min(now + Cold::LOOK);
            }
        }
        true
    }

    fn pause(&self, until: u64) {
        self.now.fetch_max(until, Relaxed);
    }

    /// Whoever asks again and again sees it go on.
    fn now(&self) -> u64 {
        self.now.fetch_add(1, Relaxed)
    }

    fn hand(&self, acts: Vec<Act>) {
        let now = self.now();
        let mut has = self.has();
        for act in &acts {
            match act {
                Act::Write { to, bytes } => {
                    let its = to / ALIGN..(to + bytes.len()).div_ceil(ALIGN);
                    has.blocks[its].fill(now);
                }
                Act::ReadAhead(range) => {
                    has.until = has.until.max(now as f64) + Cold::SEEK;
                    has.runs += 1;
                    for block in range.start / ALIGN..range.end.div_ceil(ALIGN) {
                        if has.blocks[block] == u64::MAX && has.read < Cold::MOST {
                            has.until += ALIGN as f64 / Cold::SPEED;
                            has.read += ALIGN;
                            has.blocks[block] = has.until as u64;
                        }
                    }
                }
                Act::GiveBack(_) => {}
            }
        }
        drop(has);
        self.disk.hand(acts);
    }

    fn ready(&self) -> bool {
        self.disk.ready()
    }

    fn took(&self) -> bool {
        true
    }

    fn room(&self) -> bool {
        true
    }
}

fn cold(gib: usize) -> Result<(), &'static str> {
    const PAGES: u64 = 61_000;
    const LOOKS: u64 = 2 * PAGES;
    const MINUTE: u64 = 60_000_000;
    let disk = Sparse {
        size: gib << 30,
        has: 0,
        ..Sparse::default()
    };
    // The file of a few logins has a record for each 10 KB. None of this one may leave for want of room.
    let unit = unit_with(CODE * 7 / 6, &[0]).ok_or("a unit has a form")?;
    let pages = (disk.size / unit.bytes().len()) as u64 * 8 / 10;
    {
        // Its note is none for the logins.
        let kept = Kept::open_for(Begins::FromAState, &disk, IDENTITY, ROOM, Waits::SPINNING);
        for number in 0..pages {
            kept.add(page(number), Ctx(0), 0, &unit);
            while kept.rest(number, 1_000) {}
        }
        while !kept.save() {}
        assert_eq!(kept.tally().lost, 0);
    }
    let each = disk.written() / pages;
    println!(
        "{gib} GiB, {pages} pages, {each} bytes written for each, {} of a unit",
        unit.bytes().len()
    );
    // One in twenty of what lies together is another one in the second login and in the third.
    let wants = |start: u64| {
        (0..LOOKS).map(move |n| {
            let (some, which) = (n % PAGES / 4, n % PAGES % 4);
            let other = if page(some << 8).0 % 20 == 0 {
                start
            } else {
                0
            };
            page((page(some << 8 | other << 2 | 1).0 + which) % pages)
        })
    };
    for table in [16, 32, 64, 128] {
        let file = Fetched::new(Quick(&disk), Waits::SPINNING);
        let room = Room {
            table: table << 20,
            ..ROOM
        };
        let kept = Kept::open(&file, IDENTITY, room);
        let since = used();
        let mut missing = 0;
        for page in wants(0) {
            missing += u32::from(kept.unit(page, Ctx(0), 0, &PAGE).is_none());
        }
        let took = (used() - since) * 1e6 / LOOKS as f64;
        let (tally, counts) = (kept.tally(), file.counts());
        let ((read, bytes), looks) = (tally.table, tally.pages);
        println!(
            "in memory, {table} MiB for the table: {read} of its blocks read for {looks} pages, {:.3} each, in {} looks at the file in all; {} KiB of rows; {took:.2} us of a CPU a unit; {missing} units weren't there",
            read as f64 / looks as f64,
            counts.looks,
            bytes >> 10
        );
    }
    for start in 0..3 {
        let file = Fetched::new(Cold::new(&disk), Waits::SPINNING);
        let since = Instant::now();
        let kept = Kept::open(&file, IDENTITY, ROOM);
        let opened = since.elapsed().as_secs_f64() * 1e3;
        let mut late = [0; 2];
        for (n, page) in (0..).zip(wants(start)) {
            file.host().pause(n * MINUTE / LOOKS);
            file.host().has().is_late = [false; 2];
            kept.unit(page, Ctx(0), 0, &PAGE);
            let its = file.host().has().is_late;
            late[0] += u32::from(its[0]);
            late[1] += u32::from(its[1]);
            kept.rest(file.host().now(), MINUTE / 30);
        }
        // And then nobody wants more for a while.
        for n in 0..1000 {
            file.host().pause(MINUTE + MINUTE / 30 + n * 1_000);
            kept.rest(file.host().now(), MINUTE / 30);
        }
        while !kept.save() {}
        let has = file.host().has();
        println!(
            "from the disk, login {start}: {} of {LOOKS} units late, {} of them for the table; {} MiB read ahead in {} runs, the last there at {:.1} s; opened in {opened:.1} ms",
            late[0],
            late[1],
            has.read >> 20,
            has.runs,
            has.until / 1e6
        );
    }
    Ok(())
}

fn start() -> Result<(), &'static str> {
    const PAGES: u64 = 61_000;
    const STARTS: u32 = 3;
    let disk = Sparse {
        size: 2 << 30,
        has: 1,
        ..Sparse::default()
    };
    let entries = |start: u32| [0, 20, 40, 60].map(|word| start * 100 + word);
    // Whoever comes first is a matter of chance, but only among some hundred.
    let order = |start: u64| {
        let mut pages: Vec<u64> = (0..PAGES).collect();
        pages.sort_by_key(|page| page + self::page(page << 3 | start).0 % 300);
        pages
    };
    for start in 0..STARTS {
        let unit = unit_with(CODE * 3 / 4, &entries(start)).ok_or("a unit has a form")?;
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        for (now, number) in order(start.into()).into_iter().enumerate() {
            kept.add(page(number), Ctx(0), start * 100, &unit);
            while !kept.rest(now as u64, 1_000) && !disk.ready() {}
        }
        while !kept.save() {}
    }
    let blocks = disk.blocks.lock().unwrap_or_else(PoisonError::into_inner);
    let size = (blocks.len() * ALIGN) as u64;
    drop(blocks);
    let mut looks: Vec<(u64, u64, u64)> = Vec::new();
    for (at, number) in (0..).zip(order(7)) {
        looks.push((at, number, 0));
        for again in 1..3 {
            let behind = page(number << 3 | again).0 % (PAGES - at);
            looks.push((at + behind, number, again));
        }
    }
    looks.sort_unstable();
    let count = looks.len();
    let at_hand = |more: usize| Room {
        at_hand: ROOM.at_hand + (more << 20),
        ..ROOM
    };
    for room in [ROOM, at_hand(32), at_hand(64), at_hand(128)] {
        let file = Fetched::new(Quick(&disk), Waits::SPINNING);
        let kept = Kept::open(&file, IDENTITY, room);
        let (since, mut missing) = (used(), 0);
        for (_, number, again) in &looks {
            let random = page(number << 3 | again).0;
            let word = entries(random as u32 % STARTS)[(random >> 32) as usize % 4];
            let its = kept.unit(page(*number), Ctx(0), word, &PAGE);
            missing += u32::from(its.is_none());
        }
        let used = (used() - since) * 1e6 / count as f64;
        let read = file.counts().bytes;
        println!(
            "{} MiB for units at hand: of a file of {} MiB the start read {} MiB, {:.2} times as much; {used:.2} us of a CPU for each of {count} units; {missing} were not there",
            room.at_hand >> 20,
            size >> 20,
            read >> 20,
            read as f64 / size as f64
        );
        println!("{:?}\n{:?}", file.counts(), kept.tally());
    }
    Ok(())
}

/// A first start makes some 1.5 million units of 90,000 pages, 3.9 GB in the file. A page gets some five at a time, 3.4 times, and what is made
/// of others in between is 8 MiB to 3 GiB, each doubling as often as any other. So 0.46 of the times 152 MiB at hand don't have the page any
/// more, 0.65 with 64 MiB and 0.13 with 1 GiB, by the order of the records in such a file. Everything here is an eighth of that.
fn first() -> Result<(), &'static str> {
    const PAGES: u64 = 11_250;
    const MADE: u64 = 480 << 20;
    const TIMES: u64 = 4;
    const AT_ONCE: u32 = 5;
    let chance = |number: u64, time: u64| page(number << 8 | time).0;
    // By the bytes made before.
    let mut times: Vec<(u64, u64, u32)> = Vec::new();
    for number in 0..PAGES {
        let mut at = number * MADE / PAGES;
        for time in 0..TIMES {
            let part = (chance(number, time) >> 32) as f64 / f64::from(u32::MAX);
            times.push((at, number, time as u32));
            at += ((1_u64 << 20) as f64 * 384_f64.powf(part)) as u64;
            if at >= MADE {
                break;
            }
        }
    }
    times.sort_unstable();
    // Some 60 words of a page are entries.
    let words = |number: u64, nth: u32| {
        let first = (nth * 15 + chance(number, 99) as u32 % 7) % WORDS;
        let mut words = [first, (first + 4) % WORDS, (first + 9) % WORDS];
        words.sort_unstable();
        words
    };
    for (at_hand, entries) in [(19, 0), (17, 2), (18, 1), (12, 2), (8, 2), (6, 2), (4, 2)] {
        let room = Room {
            at_hand: at_hand << 20,
            entries: entries << 20,
            ..Room::of(32 << 20)
        };
        let disk = Sparse {
            size: 2 << 30,
            has: 1,
            ..Sparse::default()
        };
        let file = Fetched::new(Quick(&disk), Waits::SPINNING);
        let kept = Kept::open(&file, IDENTITY, room);
        let (mut spent, mut made, mut hinted) = (0.0, 0_u64, 0_u64);
        for (now, &(_, number, time)) in times.iter().enumerate() {
            for nth in time * AT_ONCE..(time + 1) * AT_ONCE {
                let entries = words(number, nth);
                let unit = unit_with(1_500, &entries).ok_or("a unit has a form")?;
                let (page, since) = (page(number), used());
                let has = kept.unit(page, Ctx(0), entries[0], &PAGE).is_some();
                let mut known = Words::NONE;
                kept.known(page, Ctx(0), &mut known);
                if !has {
                    kept.add(page, Ctx(0), entries[0], &unit);
                }
                spent += used() - since;
                made += u64::from(!has);
                hinted += known
                    .0
                    .iter()
                    .map(|words| u64::from(words.count_ones()))
                    .sum::<u64>();
            }
            while !kept.rest(now as u64, 1_000) && !disk.ready() {}
        }
        let (tally, counts) = (kept.tally(), file.counts());
        println!(
            "at hand {at_hand:3} MiB, entries {entries} MiB: {made} units made at {} times, {} times a page was read, {} looks, {} MiB; {:.2} us of a CPU for each unit; {hinted} entries told",
            times.len(),
            tally.pages,
            counts.looks,
            counts.bytes >> 20,
            spent * 1e6 / made as f64
        );
        println!(
            "    {counts:?}\n    {tally:?}, {} MiB written",
            disk.written() >> 20
        );
    }
    Ok(())
}

fn notes() -> Result<(), &'static str> {
    const PAGES: u64 = 60_000;
    /// So many have their stops at one time.
    const AT_ONCE: usize = 8_000;
    // As long as those in the file of a start of macOS: half has 72 bytes at most, and a tenth 128 or more.
    let long = |number: u64| match page(number << 3).0 % 10 {
        0 => 34,
        1..6 => 60,
        6..9 => 100,
        _ => 140,
    };
    // Half of the pages of that start had notes.
    for one_in in [2, 1] {
        let disk = Sparse {
            size: 1 << 30,
            has: 1,
            ..Sparse::default()
        };
        let is_known = |number: &u64| number.is_multiple_of(one_in);
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        for number in (0..PAGES).filter(is_known) {
            let known = Profile::new(&vec![1; long(number)]).ok_or("a profile has a length")?;
            kept.profiled(page(number), Ctx(0), &known);
            while !kept.rest(number, 1_000) && !disk.ready() {}
        }
        while !kept.save() {}
        for mib in [8, 12, 16, 20, 24, 32] {
            let file = Fetched::new(Quick(&disk), Waits::SPINNING);
            let profiles = mib << 20;
            let kept = Kept::open(&file, IDENTITY, Room { profiles, ..ROOM });
            let pages: Vec<u64> = (0..PAGES).collect();
            let mut rounds = Vec::new();
            for _ in 0..3 {
                let (before, since) = (disk.records.load(Relaxed), used());
                let mut there = 0;
                for some in pages.chunks(AT_ONCE) {
                    for number in some.iter().chain(some) {
                        let known = kept.profile(page(*number), Ctx(0));
                        there += u32::from(known.is_some());
                    }
                }
                let read = disk.records.load(Relaxed) - before;
                rounds.push(format!(
                    "{read} read for {there}, {:.0} ms of a CPU",
                    (used() - since) * 1e3
                ));
            }
            println!(
                "1 of {one_in} pages has notes, {mib} MiB: {}",
                rounds.join("; ")
            );
        }
    }
    Ok(())
}

/// Twelve starts with a file of 1 GiB. Each uses the same pages, of 130 MB, and four vCPUs make 200 MB of others without a pause, for a
/// disk that takes 1 GB a second. The first start also makes units of some pages that no later one asks for, and notes what is known of them.
fn full() -> Result<(), &'static str> {
    const USED: u64 = 20_000;
    const DEAR: std::ops::Range<u64> = 1 << 32..(1 << 32) + 5_000;
    const OTHERS: u64 = 30_000;
    const STARTS: u64 = 12;
    let first = |start: u64| 1 << 33 | start << 20;
    let disk = Sparse {
        size: 1 << 30,
        has: 1,
        speed: 1000,
        ..Sparse::default()
    };
    let unit = unit().ok_or("a unit has a form")?;
    let has = |kept: &Kept<'_>, number: u64| kept.unit(page(number), Ctx(0), 0, &PAGE).is_some();
    let mut all = [const { [const { Vec::new() }; 2] }; 3];
    for start in 0..STARTS {
        let kept = Kept::open(&disk, IDENTITY, ROOM);
        let there = (0..USED).filter(|number| has(&kept, *number)).count();
        if start == 0 {
            for number in 0..USED {
                kept.add(page(number), Ctx(0), 0, &unit);
                while !kept.rest(number, 1_000) && !disk.ready() {}
            }
            let profile = Profile::new(&[1; 500]).ok_or("a profile has room")?;
            for number in DEAR {
                kept.add(page(number), Ctx(0), 0, &unit);
                kept.profiled(page(number), Ctx(0), &profile);
                while !kept.rest(number, 1_000) && !disk.ready() {}
            }
        } else {
            assert_eq!(there as u64, USED, "in start {start}");
        }
        // Every other start has a vCPU that rests now and then. In the others those with work do it all.
        let ends = AtomicBool::new(start % 2 == 0);
        let took = std::thread::scope(|scope| {
            let vcpus: Vec<_> = (0..4)
                .map(|cpu| {
                    let (kept, unit) = (&kept, self::unit);
                    scope.spawn(move || {
                        let [mut looks, mut adds] = [const { [const { Vec::new() }; 2] }; 2];
                        for number in (first(start)..)
                            .skip(cpu)
                            .step_by(4)
                            .take(OTHERS as usize / 4)
                        {
                            assert!(!timed_twice(&mut looks, || has(kept, number)));
                            // To make a page's units takes a vCPU as long as this.
                            let since = Instant::now();
                            let Some(unit) = unit() else { continue };
                            while since.elapsed() < Duration::from_micros(140) {
                                std::hint::spin_loop();
                            }
                            timed_twice(&mut adds, || kept.add(page(number), Ctx(0), 0, &unit));
                        }
                        [looks, adds]
                    })
                })
                .collect();
            let rests = scope.spawn(|| {
                let mut rests = [const { Vec::new() }; 2];
                let since = Instant::now();
                while !ends.load(Relaxed) {
                    let now = since.elapsed().as_micros() as u64;
                    if !timed_twice(&mut rests, || kept.rest(now, 200_000)) {
                        std::thread::sleep(Duration::from_micros(100));
                    }
                }
                rests
            });
            let took: Vec<_> = vcpus.into_iter().map(|vcpu| vcpu.join()).collect();
            ends.store(true, Relaxed);
            (took, rests.join())
        });
        let rests = took.1.into_iter().map(|rests| (2, rests));
        let vcpus = took.0.into_iter().flatten();
        for (which, its) in vcpus.flat_map(|its| (0..).zip(its)).chain(rests) {
            for (all, its) in all[which].iter_mut().zip(its) {
                all.extend(its);
            }
        }
        while !kept.save() {}
        let tally = kept.tally();
        println!(
            "start {start:2}: {there} of {USED} used pages were there; {} units made, {} had no room; {} MB written so far",
            tally.made,
            tally.lost,
            disk.written() >> 20
        );
    }
    let what = [
        "a vCPU looks for a page",
        "a vCPU gives a unit away",
        "a vCPU that rests writes, or sees no need",
    ];
    for (what, [took, cpu]) in what.into_iter().zip(all) {
        spread(what, took);
        spread("  of it on a CPU", cpu);
    }
    let kept = Kept::open(&disk, IDENTITY, ROOM);
    let dear = DEAR.filter(|number| has(&kept, *number)).count();
    let known = DEAR.filter(|number| kept.profile(page(*number), Ctx(0)).is_some());
    println!(
        "of {} units made with care in the first start, and what is known of their pages: {dear} and {}",
        DEAR.end - DEAR.start,
        known.count()
    );
    for start in 0..STARTS {
        let its = first(start)..first(start) + OTHERS;
        let there = its.filter(|number| has(&kept, *number)).count();
        println!("of {OTHERS} pages that start {start:2} alone used: {there}");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod real {
    use std::fs::OpenOptions;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    use std::path::Path;

    use super::*;

    struct Real {
        file: std::fs::File,
        size: usize,
        /// When the first byte was written, for how much there may be by now.
        since: Instant,
        reads: AtomicU64,
        written: AtomicU64,
    }

    impl Real {
        fn advise(&self, at: usize, len: usize, what: i32) {
            // SAFETY: it touches no memory.
            let done =
                unsafe { libc::posix_fadvise(self.file.as_raw_fd(), at as i64, len as i64, what) };
            assert_eq!(done, 0);
        }

        /// The host has nothing of it in memory from now on.
        fn forget(&self) -> io::Result<()> {
            self.file.sync_all()?;
            self.advise(0, 0, libc::POSIX_FADV_DONTNEED);
            Ok(())
        }
    }

    impl File for Real {
        fn size(&self) -> usize {
            self.size
        }

        fn read(&self, at: usize, to: &mut [u8]) -> bool {
            self.reads.fetch_add(1, Relaxed);
            self.file.read_exact_at(to, at as u64).is_ok()
        }
    }

    impl Sink for Real {
        fn ready(&self) -> bool {
            true
        }

        fn hand(&self, acts: Vec<Act>) {
            const EACH: u64 = 64 << 20;
            for act in acts {
                match act {
                    Act::Write { to, bytes } => {
                        assert!(self.file.write_all_at(&bytes, to as u64).is_ok());
                        let before = self.written.fetch_add(bytes.len() as u64, Relaxed);
                        let now = before + bytes.len() as u64;
                        if before / EACH != now / EACH {
                            assert!(self.file.sync_data().is_ok());
                            let least = Duration::from_micros(now / 50);
                            std::thread::sleep(least.saturating_sub(self.since.elapsed()));
                        }
                    }
                    Act::ReadAhead(range) => {
                        self.advise(range.start, range.len(), libc::POSIX_FADV_WILLNEED);
                    }
                    Act::GiveBack(_) => (),
                }
            }
        }
    }

    impl Disk for Real {
        fn reads(&self) -> u64 {
            self.reads.load(Relaxed)
        }

        fn written(&self) -> u64 {
            self.written.load(Relaxed)
        }
    }

    pub(super) fn long(path: &Path, gib: usize) -> io::Result<()> {
        let mut options = OpenOptions::new();
        let file = options.read(true).write(true).create_new(true).open(path)?;
        // It goes as soon as this ends, however that is.
        std::fs::remove_file(path)?;
        file.set_len((gib as u64) << 30)?;
        let disk = Real {
            file,
            size: gib << 30,
            since: Instant::now(),
            reads: AtomicU64::new(0),
            written: AtomicU64::new(0),
        };
        // Nearly full: what one run wrote alone would go there once more if it went round.
        let pages = (disk.size / RECORD) as u64 * 5 / 8;
        let unit = unit().ok_or_else(|| io::Error::other("a unit has a form"))?;
        filled(&disk, pages, &unit);
        let open = || Kept::open(&disk, IDENTITY, ROOM);
        disk.forget()?;
        let len = 32 << 20;
        let filter = Instant::now();
        disk.advise(0, len, libc::POSIX_FADV_WILLNEED);
        let mut block = [0; ALIGN];
        assert!((0..len).step_by(ALIGN).all(|at| disk.read(at, &mut block)));
        println!(
            "as much as the filter of 64 GiB is read in {:?}",
            filter.elapsed()
        );
        for (memory, is_cold) in [("nothing", true), ("all", false)] {
            println!("the host has {memory} of it in memory:");
            let (mut starts, mut firsts) = (Vec::new(), Vec::new());
            let reads = disk.reads();
            for start in 0..10 {
                if is_cold {
                    disk.forget()?;
                }
                let kept = timed(&mut starts, open);
                let its = page(pages - 1 - pages * start / 20);
                assert!(timed(&mut firsts, || kept.unit(its, Ctx(0), 0, &PAGE)).is_some());
            }
            println!(
                "a start, and its first page: {} reads",
                (disk.reads() - reads) / 10
            );
            spread("the next start", starts);
            spread("its first page", firsts);
            if is_cold {
                disk.forget()?;
            }
            let kept = open();
            let (mut others, mut its, mut there) = (Vec::new(), Vec::new(), 0);
            for number in 0..5_000 {
                let other = page(pages + number);
                assert!(timed(&mut others, || kept.unit(other, Ctx(0), 0, &PAGE)).is_none());
                let one = page(pages - 1 - number * (pages / 2 / 5_000));
                there += u32::from(timed(&mut its, || kept.unit(one, Ctx(0), 0, &PAGE)).is_some());
            }
            spread("a page that the file doesn't have", others);
            spread("a page that it has", its);
            println!("{there} of 5000 were there");
        }
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let gib = std::env::var("TABLE_GIB");
    let gib: usize = gib.ok().and_then(|gib| gib.parse().ok()).unwrap_or(1);
    #[cfg(target_os = "linux")]
    if let Some(path) = std::env::var_os("TABLE_FILE") {
        return Ok(real::long(path.as_ref(), gib)?);
    }
    match std::env::var("TABLE_CASE").as_deref() {
        Ok("full") => full()?,
        Ok("login") => login()?,
        Ok("start") => start()?,
        Ok("first") => first()?,
        Ok("notes") => notes()?,
        Ok("cold") => cold(gib)?,
        _ => long(gib)?,
    }
    Ok(())
}
