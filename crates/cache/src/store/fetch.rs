//! The file as a host gives it, which no vCPU ever waits for a disk for (docs/interfaces.md, section 8). A hot path: each page of code that isn't
//! at hand is looked for here first.
//!
//! What the host has in its memory it copies at once to where it is wanted, on the CPU of whoever asks: some microseconds ([`Host::fetch`]). What
//! it hasn't it says so, and brings it there. Whoever wants it goes on without it at once ([`Miss::Late`]), as if the file had nothing of the
//! page, and whoever looks later finds it. A page needs one or two units at first, and they are made in less time than a disk takes
//! (docs/measurements.md). Only a machine's start and its end wait ([`File::read`]).
//!
//! Nothing stays here: the host's memory has the file's bytes once already. And nothing is read from bytes that are being written.

use alloc::vec::Vec;
use core::ops::Range;

use super::{Act, File, Miss, Sink};
use crate::lock::{Lock, Waits};

/// So many microseconds are between two questions of whoever waits: each makes the vCPU leave the guest.
const PAUSE: u64 = 60;

/// Bytes of the file that somebody wants.
#[derive(Debug)]
pub struct Part {
    pub at: usize,
    /// Where they go: as many as this is long.
    pub bytes: Vec<u8>,
    /// Whether they are there. [`Miss::Late`] before anybody has looked.
    pub had: Result<(), Miss>,
}

impl Part {
    /// `None`: there is no memory for them.
    #[must_use]
    pub fn new(at: usize, len: usize) -> Option<Part> {
        Some(Part::with(at, zeros(len)?))
    }

    pub(super) const fn with(at: usize, bytes: Vec<u8>) -> Part {
        let had = Err(Miss::Late);
        Part { at, bytes, had }
    }

    #[must_use]
    pub fn is_late(&self) -> bool {
        self.had == Err(Miss::Late)
    }
}

pub(super) fn zeros(len: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).ok()?;
    bytes.resize(len, 0);
    Some(bytes)
}

/// Whoever has the file.
pub trait Host: Sync {
    /// Its bytes. The number does not change.
    fn size(&self) -> usize;

    /// Copies those of the late ones that it has in its memory, and has the others brought there. `had` says which is which. It never waits for a
    /// disk. False: some it didn't even look for, as too many vCPUs ask just now.
    fn fetch(&self, parts: &mut [Part]) -> bool;

    /// In microseconds.
    fn now(&self) -> u64;

    /// Comes back at that time.
    fn pause(&self, until: u64);

    /// These three as [`Sink`] has them.
    fn ready(&self) -> bool;
    fn took(&self) -> bool;
    fn hand(&self, acts: Vec<Act>);

    /// As [`Sink`] has it.
    fn room(&self) -> bool;

    /// As [`File`] has it.
    fn memory(&self, len: usize) -> Option<Vec<u8>> {
        zeros(len)
    }
}

/// A [`Host`]'s file, as the store reads and writes it.
pub struct Fetched<H> {
    host: H,
    has: Lock<Notes>,
}

/// What came of what was looked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// So often somebody looked, for so many parts, which took so many microseconds together. Who comes again for a late part counts again.
    pub looks: u64,
    pub parts: u64,
    /// So many bytes came. What a disk read for them is something else.
    pub bytes: u64,
    pub took: u64,
    /// So often somebody went on without all of it.
    pub late: u64,
    /// Of those, so often it was being written, and so often the host had no time to look. All others had a disk to wait for.
    pub written: u64,
    pub unasked: u64,
    /// So many parts nobody looked for, as there was no memory for them. They are in none of the other numbers.
    pub short: u64,
}

/// Why something isn't there.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Why {
    /// It comes from a disk.
    Away,
    /// It was being written, or perhaps was.
    Written,
    /// The host had no time to look.
    Unasked,
}

struct Notes {
    /// So many lists were handed over, and what the last one writes.
    lists: u64,
    writes: Vec<Range<usize>>,
    counts: Counts,
}

impl Notes {
    /// Whether the last list writes to one of these.
    fn writes_to(&self, parts: &[Part]) -> bool {
        self.writes.iter().any(|its| {
            parts
                .iter()
                .any(|part| its.start < part.at + part.bytes.len() && part.at < its.end)
        })
    }
}

impl<H: Host> Fetched<H> {
    pub const fn new(host: H, waits: Waits) -> Fetched<H> {
        let has = Notes {
            lists: 0,
            writes: Vec::new(),
            counts: Counts {
                looks: 0,
                parts: 0,
                bytes: 0,
                took: 0,
                late: 0,
                written: 0,
                unasked: 0,
                short: 0,
            },
        };
        Fetched {
            host,
            has: Lock::new(has, waits),
        }
    }

    pub const fn host(&self) -> &H {
        &self.host
    }

    pub fn counts(&self) -> Counts {
        self.has.lock().counts
    }

    /// Asks once, or until all are there.
    fn fetch(&self, parts: &mut [Part], waits: bool) {
        let size = self.host.size();
        for part in &mut *parts {
            let end = part.at.checked_add(part.bytes.len());
            if end.is_none_or(|end| end > size) {
                part.had = Err(Miss::Gone);
            }
        }
        let since = self.host.now();
        let why = loop {
            let why = self.once(parts);
            if why.is_none() || !waits {
                break why;
            }
            self.host.pause(self.host.now() + PAUSE);
        };
        let now = self.host.now();
        let counts = &mut self.has.lock().counts;
        counts.looks += 1;
        counts.parts += parts.len() as u64;
        let came = parts.iter().filter(|part| part.had.is_ok());
        counts.bytes += came.map(|part| part.bytes.len() as u64).sum::<u64>();
        counts.took += now.saturating_sub(since);
        counts.late += u64::from(why.is_some());
        counts.written += u64::from(why == Some(Why::Written));
        counts.unasked += u64::from(why == Some(Why::Unasked));
    }

    /// Asks once. `None`: none of them is late.
    fn once(&self, parts: &mut [Part]) -> Option<Why> {
        let lists = {
            let has = self.has.lock();
            if has.writes_to(parts) && !self.host.ready() {
                return Some(Why::Written);
            }
            has.lists
        };
        let is_asked = self.host.fetch(parts);
        let has = self.has.lock();
        // Of more than one that came meanwhile, nobody knows what the first has written.
        let is_other = match has.lists - lists {
            0 => false,
            1 => has.writes_to(parts),
            _ => true,
        };
        drop(has);
        if is_other {
            let had = parts.iter_mut().filter(|part| part.had.is_ok());
            had.for_each(|part| part.had = Err(Miss::Late));
        }
        let why = match (is_other, is_asked) {
            (true, _) => Why::Written,
            (_, false) => Why::Unasked,
            (false, true) => Why::Away,
        };
        parts.iter().any(Part::is_late).then_some(why)
    }
}

impl<H: Host> File for Fetched<H> {
    fn size(&self) -> usize {
        self.host.size()
    }

    /// Waits as long as it takes: for the machine's start and its end.
    fn read(&self, at: usize, to: &mut [u8]) -> bool {
        let Some(part) = Part::new(at, to.len()) else {
            return false;
        };
        let mut part = [part];
        self.fetch(&mut part, true);
        let [part] = part;
        to.copy_from_slice(&part.bytes);
        part.had.is_ok()
    }

    fn look(&self, parts: &mut [Part]) {
        if !parts.is_empty() {
            self.fetch(parts, false);
        }
    }

    fn now(&self) -> Option<u64> {
        Some(self.host.now())
    }

    fn memory(&self, len: usize) -> Option<Vec<u8>> {
        let bytes = self.host.memory(len);
        if bytes.is_none() {
            self.has.lock().counts.short += 1;
        }
        bytes
    }
}

impl<H: Host> Sink for Fetched<H> {
    fn ready(&self) -> bool {
        self.host.ready()
    }

    fn took(&self) -> bool {
        self.host.took()
    }

    fn hand(&self, acts: Vec<Act>) {
        let writes = acts.iter().filter_map(|act| match act {
            Act::Write { to, bytes } => Some(*to..to + bytes.len()),
            Act::GiveBack(range) => Some(range.clone()),
            Act::ReadAhead(_) => None,
        });
        let mut has = self.has.lock();
        has.writes.clear();
        has.writes.extend(writes);
        has.lists += 1;
        // Nobody may look in between: these writes would seem to be done.
        self.host.hand(acts);
    }

    fn room(&self) -> bool {
        self.host.room()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use alloc::vec;
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

    use super::*;
    use crate::store::ALIGN;

    const SIZE: usize = 100 * ALIGN;

    /// A host whose disk is as slow as it is told to be.
    #[derive(Default)]
    struct Slow {
        file: Mutex<Vec<u8>>,
        /// What it has in memory, by where the parts begin, and what it was asked for besides.
        there: Mutex<BTreeSet<usize>>,
        asked: Mutex<BTreeSet<usize>>,
        /// There is no memory for what is read.
        is_short: AtomicBool,
        list: Mutex<Vec<Act>>,
        now: AtomicU64,
        /// It has all of it in memory.
        is_quick: AtomicBool,
        fails: AtomicBool,
        /// Something to do in the middle of the next fetch.
        meanwhile: Mutex<Option<Meanwhile>>,
    }

    type Meanwhile = std::boxed::Box<dyn FnOnce(&Slow) + Send>;

    impl Slow {
        /// Does the next write of the list.
        fn write(&self) {
            let mut list = self.list.lock().unwrap();
            if list.is_empty() {
                return;
            }
            let mut file = self.file.lock().unwrap();
            match list.remove(0) {
                Act::Write { to, bytes } => file[to..to + bytes.len()].copy_from_slice(&bytes),
                Act::GiveBack(range) => file[range].fill(0),
                Act::ReadAhead(_) => {}
            }
        }

        /// The disk has given all that was asked for.
        fn answer(&self) {
            self.there
                .lock()
                .unwrap()
                .append(&mut self.asked.lock().unwrap());
        }
    }

    impl Host for Slow {
        fn size(&self) -> usize {
            SIZE
        }
        fn memory(&self, len: usize) -> Option<Vec<u8>> {
            (!self.is_short.load(Relaxed)).then(|| zeros(len)).flatten()
        }
        fn fetch(&self, parts: &mut [Part]) -> bool {
            for part in parts.iter_mut().filter(|part| part.is_late()) {
                if self.fails.load(Relaxed) {
                    part.had = Err(Miss::Gone);
                } else if self.is_quick.load(Relaxed)
                    || self.there.lock().unwrap().contains(&part.at)
                {
                    let end = part.at + part.bytes.len();
                    part.bytes
                        .copy_from_slice(&self.file.lock().unwrap()[part.at..end]);
                    part.had = Ok(());
                } else {
                    self.asked.lock().unwrap().insert(part.at);
                }
            }
            let meanwhile = self.meanwhile.lock().unwrap().take();
            if let Some(meanwhile) = meanwhile {
                meanwhile(self);
            }
            true
        }
        fn now(&self) -> u64 {
            self.now.load(Relaxed)
        }
        fn pause(&self, until: u64) {
            self.now.fetch_max(until, Relaxed);
        }
        fn hand(&self, acts: Vec<Act>) {
            let mut list = self.list.lock().unwrap();
            assert!(list.is_empty(), "the last one isn't done");
            *list = acts;
        }
        fn ready(&self) -> bool {
            self.list.lock().unwrap().is_empty()
        }
        fn took(&self) -> bool {
            true
        }
        fn room(&self) -> bool {
            true
        }
    }

    fn slow() -> Fetched<Slow> {
        let block = |n: usize| [n as u8 | 1; ALIGN];
        let slow = Slow {
            file: Mutex::new((0..SIZE / ALIGN).flat_map(block).collect()),
            ..Slow::default()
        };
        Fetched::new(slow, Waits::SPINNING)
    }

    /// Whether these bytes are there, and right.
    fn has(file: &Fetched<Slow>, at: usize, len: usize) -> Result<(), Miss> {
        let mut parts = [Part::new(at, len).unwrap()];
        file.look(&mut parts);
        parts[0].had?;
        let its = &file.host.file.lock().unwrap()[at..at + len];
        assert_eq!(parts[0].bytes, its);
        Ok(())
    }

    #[test]
    fn what_there_is_no_memory_for_is_counted_by_itself() {
        let file = Fetched::new(Slow::default(), Waits::SPINNING);
        assert!(file.memory(ALIGN).is_some());
        file.host.is_short.store(true, Relaxed);
        assert!(file.memory(ALIGN).is_none());
        let counts = file.counts();
        assert_eq!((counts.short, counts.looks, counts.late), (1, 0, 0));
    }

    /// A wait costs more than the units that a page needs at first, whatever the disk.
    #[test]
    fn what_a_disk_has_to_give_is_late_and_nobody_waits_for_it() {
        let file = slow();
        for _ in 0..3 {
            assert_eq!(has(&file, 5000, 200), Err(Miss::Late));
        }
        file.host.answer();
        assert_eq!(has(&file, 5000, 200), Ok(()));
        assert_eq!(file.host.now(), 0);
        let counts = file.counts();
        assert_eq!((counts.looks, counts.late), (4, 3));
        assert_eq!((counts.written, counts.unasked), (0, 0));
        assert_eq!(has(&file, SIZE - 10, 11), Err(Miss::Gone));
    }

    #[test]
    fn what_the_host_has_in_memory_is_there_at_once() {
        let file = slow();
        file.host.is_quick.store(true, Relaxed);
        for at in (0..SIZE - 7000).step_by(33_333) {
            assert_eq!(has(&file, at, 7000), Ok(()));
        }
        assert_eq!(has(&file, SIZE - 1, 1), Ok(()));
        let counts = file.counts();
        assert_eq!((counts.late, counts.took), (0, 0));
    }

    #[test]
    fn one_part_that_fails_takes_no_other_with_it() {
        let file = slow();
        file.host.there.lock().unwrap().insert(100);
        let mut parts =
            [(100, 10), (SIZE, 20), (9000, 40)].map(|(at, len)| Part::new(at, len).unwrap());
        file.look(&mut parts);
        let had = parts.map(|part| part.had);
        assert_eq!(had, [Ok(()), Err(Miss::Gone), Err(Miss::Late)]);
        // Of a start with a full host the log said that 99.9 GB were read, most of them bytes that hadn't come.
        let counts = file.counts();
        assert_eq!((counts.parts, counts.bytes), (3, 10));
    }

    #[test]
    fn whoever_reads_at_the_start_waits_for_a_disk_too() {
        let file = slow();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while file.host.asked.lock().unwrap().is_empty() {
                    std::thread::yield_now();
                }
                file.host.answer();
            });
            assert!(file.read(5005, &mut [0; 10]));
        });
        file.host.fails.store(true, Relaxed);
        assert!(!file.read(6000, &mut [0; 10]));
        assert_eq!(has(&file, 6000, 10), Err(Miss::Gone));
    }

    #[test]
    fn what_was_read_as_it_was_written_is_late() {
        for lists in 1..3 {
            let file = std::sync::Arc::new(slow());
            file.host.is_quick.store(true, Relaxed);
            let its = file.clone();
            let writes = move |host: &Slow| {
                for n in 0..lists {
                    // Of two lists only the first one writes there.
                    let to = 7 * ALIGN * (n + 1);
                    let bytes = vec![0xee; ALIGN];
                    its.hand(vec![Act::Write { to, bytes }]);
                    host.write();
                }
            };
            *file.host.meanwhile.lock().unwrap() = Some(std::boxed::Box::new(writes));
            assert_eq!(has(&file, 7 * ALIGN + 5, 20), Err(Miss::Late));
            assert_eq!(file.counts().written, 1);
            assert_eq!(has(&file, 7 * ALIGN + 5, 20), Ok(()));
        }
    }

    /// Whatever is read is what was written last, though reads and writes are done at any time and in any order, and nobody ever waits.
    #[test]
    fn nobody_sees_anything_but_what_was_written_last() {
        let (mut seen, mut late) = (0, 0);
        for seed in 0..200_u64 {
            let file = slow();
            let mut newest = file.host.file.lock().unwrap().clone();
            let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut random = move |below: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 20) as usize % below
            };
            for step in 0..300 {
                match random(6) {
                    0 if file.ready() => {
                        let acts = (0..=random(3)).map(|_| {
                            let blocks = 1 + random(20);
                            let to = random(SIZE / ALIGN - blocks) * ALIGN;
                            let range = to..to + blocks * ALIGN;
                            if random(4) == 0 {
                                newest[range.clone()].fill(0);
                                return Act::GiveBack(range);
                            }
                            newest[range].fill(step as u8);
                            let bytes = vec![step as u8; blocks * ALIGN];
                            Act::Write { to, bytes }
                        });
                        file.hand(acts.collect());
                    }
                    1 | 2 => file.host.write(),
                    3 => file.host.answer(),
                    _ => {
                        let parts = (0..=random(3)).map(|_| {
                            let len = 1 + random(9000);
                            // So that some come again.
                            Part::new(random(20) * (SIZE - len) / 20, len).unwrap()
                        });
                        let mut parts: Vec<Part> = parts.collect();
                        let since = file.host.now();
                        file.look(&mut parts);
                        for part in &parts {
                            let is_there = part.had.is_ok();
                            let its = &newest[part.at..part.at + part.bytes.len()];
                            assert!(!is_there || part.bytes == its, "seed {seed}, step {step}");
                            *if is_there { &mut seen } else { &mut late } += 1;
                        }
                        assert_eq!(file.host.now(), since);
                    }
                }
            }
        }
        assert!(seen > 1000 && late > 1000, "{seen} and {late}");
    }
}
