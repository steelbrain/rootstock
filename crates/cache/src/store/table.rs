//! Where the file says for each page of code where its records are, so that neither a start nor the memory has to have the index of
//! all batches. A hot path: whoever comes to a page of code that isn't at hand asks here first.
//!
//! It is a table of blocks, between the heads and the ring. A page's digest says in which one its rows are. A batch says by itself
//! what is in it, so the rows of the newest are in memory alone, and go to the table some thousand at once: each block is read, gets
//! its new rows, loses those of batches that have left, and is written ([`Merge`]). If it is full the oldest go. A block that is torn
//! or damaged counts as empty: the units are made again.
//!
//! Only so many blocks are in use as the rows need. When that is too few there are twice as many: each has a second one
//! then, which gets those of its pages whose digests have one bit more. A block is written before anybody looks for it there, and
//! the first keeps all until then.
//!
//! In front of the table is a [`Filter`], which is in memory as well: for each block 1,024 bits, four of which each of its pages sets.
//! So that the file has nothing of a page is known without a read of it, but for one page in some hundred.
//!
//! The rows of the blocks that were looked at stay in memory ([`Rows`]): a page's digest is as good as a random number, so what lies beside a
//! block in the file is of no use for the next page. They take 4 MiB for each GiB of the file, a quarter of what its table
//! has.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::{Bound, Range};

use regret::Bound as Kind;

use super::kept::{Half, NODE, Page, named};
use super::sums::sum;
use super::{ALIGN, Act, File, Late, Miss, PageDigest, Record};
use crate::lock::{Lock, Waits};
use crate::queue::Queue;
use image::reader::{Reader, Short};

const ROW: usize = size_of::<Record>();
/// A block's sum, its number and the count of its rows are as long as this.
const HEADER: usize = 16;
/// The rows of a block.
const ROWS: usize = (ALIGN - HEADER) / ROW;
/// More blocks come into use before those that are have more rows than this on average. A page's rows are all in one block, three of them on
/// average and up to 38 after a start of macOS. So with two thirds of a block one row in fifty would find no room, and with one third
/// one in some thousand.
const FULL: u64 = 34;
/// The ring has so many blocks for one of the table at most. A record of units takes some 6.5 KiB on
/// average. In a file that is full its blocks have some 50 rows then, and the oldest leave soon.
const SHARE: u64 = 64;
/// So often a block is read whose sum isn't right: it may be written just then.
const TRIES: usize = 3;
/// A block of the filter in words. It has a line for so many of the table, and its sum where one more would be.
const WORDS: usize = ALIGN / 8;
const LINE: usize = 16;
const LINES: usize = WORDS / LINE - 1;
/// So many blocks a step of a merge writes at most: some 30 microseconds of a vCPU.
const STEP: usize = 16;
/// Of a table whose rows all have room in memory so many blocks are read at once, which costs hardly more than one.
const TOGETHER: u64 = 16;
/// What the rows of a block take in memory: 25 of them, on average.
const TAKEN: u64 = 1 << 10;

/// How the blocks behind the heads are shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Shape {
    /// Where the filter begins.
    from: u64,
    /// How many the table has at most: a power of two.
    blocks: u64,
}

impl Shape {
    /// For so many blocks from `from` on, table, filter and ring together.
    pub(super) const fn new(from: u64, all: u64) -> Shape {
        Shape {
            from,
            blocks: all.div_ceil(SHARE).next_power_of_two(),
        }
    }

    /// The same as a head tells it.
    pub(super) fn with(from: u64, blocks: u64) -> Option<Shape> {
        // A file has fewer than 2^52 blocks.
        (blocks.is_power_of_two() && blocks < 1 << 45).then_some(Shape { from, blocks })
    }

    pub(super) const fn blocks(self) -> u64 {
        self.blocks
    }

    /// The first block behind it.
    pub(super) const fn end(self) -> u64 {
        self.table() + self.blocks
    }

    const fn table(self) -> u64 {
        self.from + self.blocks.div_ceil(LINES as u64)
    }

    /// The bytes of the filter that are in use, and those of the table.
    pub(super) const fn used(self, wide: u64) -> [Range<usize>; 2] {
        let (from, table) = (self.from as usize * ALIGN, self.table() as usize * ALIGN);
        let filter = wide.div_ceil(LINES as u64) as usize * ALIGN;
        [from..from + filter, table..table + wide as usize * ALIGN]
    }

    /// Where a block of the table lies in the file.
    pub(super) fn at(self, slot: u64) -> usize {
        (self.table() + slot) as usize * ALIGN
    }

    #[cfg(test)]
    pub(super) fn read(self, file: &dyn File, slot: u64) -> Result<Vec<Record>, Late> {
        let mut all = self.read_all(file, slot..slot + 1, slot)?;
        Ok(all.pop().map_or_else(Vec::new, |(_, rows)| rows))
    }

    /// The rows of these blocks, without those that are damaged or that the disk doesn't give. `wanted`: the one that this is for.
    fn read_all(
        self,
        file: &dyn File,
        slots: Range<u64>,
        wanted: u64,
    ) -> Result<Vec<(u64, Vec<Record>)>, Late> {
        let mut all = Vec::with_capacity((slots.end - slots.start) as usize);
        for _ in 0..TRIES {
            all.clear();
            let len = (slots.end - slots.start) as usize * ALIGN;
            let bytes = match file.one(self.at(slots.start), len) {
                Ok(bytes) => bytes,
                Err(Miss::Late) => return Err(Late::Away),
                Err(Miss::Gone) => break,
            };
            let blocks = slots.clone().zip(bytes.as_chunks().0);
            all.extend(
                blocks.filter_map(|(slot, its)| Some((slot, Shape::block(slot, its).ok()?))),
            );
            if all.iter().any(|(slot, _)| *slot == wanted) {
                break;
            }
        }
        Ok(all)
    }

    fn block(slot: u64, bytes: &[u8; ALIGN]) -> Result<Vec<Record>, Short> {
        let mut read = Reader(bytes);
        let (its_sum, number, count) = (read.array()?, read.u32()?, read.u32()? as usize);
        if its_sum != sum(slot, &bytes[8..]).to_le_bytes() {
            let is_empty = *bytes == [0; ALIGN];
            return if is_empty { Ok(Vec::new()) } else { Err(Short) };
        }
        if u64::from(number) != slot || count > ROWS {
            return Err(Short);
        }
        (0..count).map(|_| read.array().map(Record::of)).collect()
    }

    fn write(self, slot: u64, rows: Vec<Record>) -> Write {
        let mut line = [0; LINE];
        let mut bytes = Vec::with_capacity(ALIGN);
        bytes.extend([0; 8]);
        bytes.extend((slot as u32).to_le_bytes());
        bytes.extend((rows.len() as u32).to_le_bytes());
        for row in &rows {
            bytes.extend(row.bytes());
            bits(row.page).for_each(|(at, bit)| line[at] |= bit);
        }
        bytes.resize(ALIGN, 0);
        let its_sum = sum(slot, &bytes[8..]).to_le_bytes();
        bytes[..8].copy_from_slice(&its_sum);
        let to = self.at(slot);
        Write {
            act: Act::Write { to, bytes },
            slot,
            line,
            rows,
        }
    }
}

/// The table as whoever looks for a page sees it: what was read of it once stays, up to a bound.
pub(super) struct Rows {
    shape: Shape,
    /// The bytes that they may take.
    most: usize,
    has: Lock<Blocks>,
}

struct Blocks {
    /// By their numbers, and whether somebody has looked at it since it was last its turn to go.
    of: BTreeMap<u64, (Vec<Record>, bool)>,
    /// Each of those, the next to go first.
    order: Queue<u64>,
    bytes: usize,
    most: usize,
    /// So often some were written. What was read before that is old.
    written: u64,
    /// So many were read from the file.
    read: u64,
}

impl Rows {
    pub(super) const fn new(shape: Shape, most: usize, waits: Waits) -> Rows {
        let has = Blocks {
            of: BTreeMap::new(),
            order: Queue::new(),
            bytes: 0,
            most,
            written: 0,
            read: 0,
        };
        Rows {
            shape,
            most,
            has: Lock::new(has, waits),
        }
    }

    pub(super) const fn shape(&self) -> Shape {
        self.shape
    }

    /// So many blocks were read from the file, and so many bytes the rows take.
    pub(super) fn counts(&self) -> (u64, u64) {
        let has = self.has.lock();
        (has.read, has.bytes as u64)
    }

    /// The blocks that are read when somebody wants this one, while there is room.
    pub(super) fn read_with(&self, slot: u64, wide: u64) -> Range<u64> {
        if wide * TAKEN > self.most as u64 {
            return slot..slot + 1;
        }
        let first = slot - slot % TOGETHER;
        first..wide.min(first + TOGETHER)
    }

    /// The rows of a page in a context, by the order of the file, but for those of batches before `first`. `wide`: so many blocks are
    /// in use.
    pub(super) fn of(
        &self,
        file: &dyn File,
        wide: u64,
        page: &Page,
        first: u64,
    ) -> Result<Vec<Record>, Late> {
        let is_its = |row: &&Record| row.key() == *page && u64::from(row.batch) >= first;
        self.look(file, slot(page.0, wide), wide, |rows| {
            rows.iter().filter(is_its).copied().collect()
        })
    }

    /// Does `then` with the rows of a block.
    fn look<T>(
        &self,
        file: &dyn File,
        slot: u64,
        wide: u64,
        then: impl FnOnce(&[Record]) -> T,
    ) -> Result<T, Late> {
        let mut has = self.has.lock();
        if let Some((rows, is_used)) = has.of.get_mut(&slot) {
            *is_used = true;
            return Ok(then(rows));
        }
        let since = regret::now();
        let written = has.written;
        // It has more rows than most have, or others were written.
        let is_full = has.bytes + TOGETHER as usize * (NODE + ALIGN) > has.most;
        drop(has);
        let slots = if is_full {
            slot..slot + 1
        } else {
            self.read_with(slot, wide)
        };
        let all = self.shape.read_all(file, slots, slot)?;
        regret::needed(Kind::Table, regret::hash(&[slot])).took(since);
        let its = all.iter().find(|(its, _)| *its == slot);
        let done = then(its.map_or(&[], |(_, rows)| rows));
        let mut has = self.has.lock();
        has.read += all.len() as u64;
        if has.written == written {
            for (slot, rows) in all {
                has.put(slot, rows);
            }
        }
        Ok(done)
    }

    /// These were handed to the host to be written, so that whoever reads them now has them like this.
    pub(super) fn written(&self, blocks: Vec<(u64, Vec<Record>)>) {
        let mut has = self.has.lock();
        has.written += 1;
        for (slot, rows) in blocks {
            has.put(slot, rows);
        }
    }
}

impl Blocks {
    fn put(&mut self, slot: u64, mut rows: Vec<Record>) {
        rows.shrink_to_fit();
        self.bytes += taken(&rows);
        if let Some((old, _)) = self.of.insert(slot, (rows, true)) {
            self.bytes -= taken(&old);
        } else {
            self.order.push_back(slot);
        }
        regret::filled(Kind::Table, self.bytes as u64, self.most as u64);
        while self.bytes > self.most
            && let Some(slot) = self.order.pop_front()
        {
            match self.of.get_mut(&slot) {
                Some((_, is_used)) if *is_used => {
                    *is_used = false;
                    self.order.push_back(slot);
                }
                _ => {
                    regret::thrown(Kind::Table, regret::hash(&[slot]));
                    let gone = self.of.remove(&slot);
                    self.bytes -= gone.map_or(0, |(rows, _)| taken(&rows));
                }
            }
        }
    }
}

/// What a block's rows take in memory.
fn taken(rows: &[Record]) -> usize {
    NODE + image::block(rows)
}

/// Which of so many blocks has the rows of a page. [Those](super::salted) of one block follow each other, however many there are.
pub(super) const fn slot(page: PageDigest, wide: u64) -> u64 {
    page.0.reverse_bits() & (wide - 1)
}

/// What the filter says of a block.
type Line = [u64; LINE];
/// Of a block.
pub(super) struct Write {
    pub(super) act: Act,
    pub(super) slot: u64,
    /// What the filter says of it.
    pub(super) line: Line,
    pub(super) rows: Vec<Record>,
}

/// Four of a line's bits. The highest ones of the number chose the line.
fn bits(page: PageDigest) -> impl Iterator<Item = (usize, u64)> {
    (0..4).map(move |n| {
        let bit = (page.0 >> (10 * n)) as usize % (LINE * 64);
        (bit / 64, 1 << (bit % 64))
    })
}

/// Which pages the table may have something of: its blocks as they are in the file, but for the sums.
///
/// Each block is `WORDS` long, and never on the stack: that of the monitor's start is full enough.
pub(super) struct Filter(Vec<Box<[u64]>>);

impl Filter {
    /// Reads it. `wide`: so many blocks of the table are in use.
    pub(super) fn open(file: &dyn File, shape: Shape, wide: u64) -> Filter {
        let [used, _] = shape.used(wide);
        /// So many blocks are read at once: a full file has thousands.
        const AT_ONCE: usize = 64 * ALIGN;
        let mut bytes = vec![0; AT_ONCE];
        let mut blocks = Vec::with_capacity(used.len().div_ceil(ALIGN));
        for from in used.clone().step_by(AT_ONCE) {
            let bytes = &mut bytes[..AT_ONCE.min(used.end - from)];
            let had = file.read(from, bytes);
            for (at, bytes) in (from..).step_by(ALIGN).zip(bytes.chunks(ALIGN)) {
                let (its_sum, rest) = bytes.split_at(8);
                let is_sound = had && its_sum == sum(at as u64, rest).to_le_bytes();
                let words = bytes.as_chunks::<8>().0;
                // If it is damaged there may be something.
                let word = |at: usize| words.get(at).filter(|_| is_sound);
                let words = (0..WORDS)
                    .map(|at| word(at).map_or(u64::MAX, |word| u64::from_le_bytes(*word)));
                blocks.push(words.collect());
            }
        }
        Filter(blocks)
    }

    /// Whether the table may have rows of a page.
    pub(super) fn may_have(&self, page: PageDigest, wide: u64) -> bool {
        if wide == 0 {
            return false;
        }
        let (block, line) = Filter::at(slot(page, wide));
        let Some(block) = self.0.get(block) else {
            return false;
        };
        bits(page).all(|(at, bit)| block[line + at] & bit != 0)
    }

    pub(super) fn put(&mut self, slot: u64, line: &Line) {
        let (block, at) = Filter::at(slot);
        self.grow(block + 1);
        self.0[block][at..at + LINE].copy_from_slice(line);
    }

    fn grow(&mut self, blocks: usize) {
        while self.0.len() < blocks {
            self.0.push(vec![0; WORDS].into());
        }
    }

    /// The block with the line of a block of the table, and where it is there.
    const fn at(slot: u64) -> (usize, usize) {
        let (block, line) = (slot as usize / LINES, slot as usize % LINES);
        (block, LINE * (line + 1))
    }

    /// Some of its blocks, but for the sums.
    pub(super) fn bytes(&mut self, blocks: Range<usize>) -> Vec<u8> {
        self.grow(blocks.end);
        let words = self.0[blocks].iter().flat_map(|block| block.iter());
        words.flat_map(|word| word.to_le_bytes()).collect()
    }

    /// The write that has these blocks from `first` on in the file.
    pub(super) fn write(shape: Shape, first: usize, mut bytes: Vec<u8>) -> Act {
        let to = (shape.from as usize + first) * ALIGN;
        let (blocks, _) = bytes.as_chunks_mut::<ALIGN>();
        for (block, bytes) in blocks.iter_mut().enumerate() {
            let its_sum = sum((to + block * ALIGN) as u64, &bytes[8..]).to_le_bytes();
            bytes[..8].copy_from_slice(&its_sum);
        }
        Act::Write { to, bytes }
    }
}

/// Rows on their way to the table.
pub(super) struct Merge {
    rows: Arc<Half<Vec<Record>>>,
    /// Where the batches end that they are of.
    to: u64,
    /// So many blocks are in use, and so many are to be.
    wide: u64,
    needed: u64,
    /// So many rows the table has.
    there: u64,
    /// The pages up to this one are there.
    last: Option<Page>,
    /// So many blocks have their second one.
    split: u64,
    /// The next block of the filter to write.
    filter: usize,
}

/// What is to be done next. All that came before has to be in the file.
pub(super) enum Step {
    /// These writes, and the filter gets their lines.
    Blocks(Vec<Write>),
    /// Writes of these blocks of the filter.
    Filter(Range<usize>),
    /// A head that says that so many blocks are in use.
    Wider(u64),
    /// A head that says that the table has the rows of all batches before `to`.
    Done { to: u64, has: Has },
    /// Nothing: what the next one needs is still on its way from the disk.
    Late,
}

/// What the table has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Has {
    /// So many of its blocks are in use. 0: there was never a merge.
    pub(super) wide: u64,
    /// So many rows are there. A crash may leave it those of a merge out.
    pub(super) rows: u64,
}

impl Merge {
    /// `count`: so many rows these are. `to`: where the batches end that they are of.
    pub(super) fn new(
        rows: Arc<Half<Vec<Record>>>,
        count: usize,
        to: u64,
        shape: Shape,
        has: Has,
    ) -> Merge {
        let needed = (has.rows + count as u64).div_ceil(FULL);
        let needed = needed.next_power_of_two().min(shape.blocks);
        let wide = if has.wide == 0 { needed } else { has.wide };
        Merge {
            rows,
            to,
            wide,
            needed,
            there: has.rows,
            last: None,
            split: 0,
            filter: 0,
        }
    }

    /// `first`: what is before this place has left the ring.
    pub(super) fn step(&mut self, file: &dyn File, table: &Rows, first: u64) -> Step {
        let is_split = self.wide < self.needed;
        let mut writes = Vec::with_capacity(STEP);
        let had = if is_split {
            self.split(file, table, first, &mut writes)
        } else {
            self.add(file, table, first, &mut writes)
        };
        if !writes.is_empty() {
            return Step::Blocks(writes);
        }
        if had.is_err() {
            return Step::Late;
        }
        let wide = if is_split { 2 * self.wide } else { self.wide };
        let blocks = (wide as usize).div_ceil(LINES);
        if self.filter < blocks {
            let some = self.filter..blocks.min(self.filter + STEP);
            self.filter = some.end;
            return Step::Filter(some);
        }
        if is_split {
            (self.wide, self.split, self.filter) = (wide, 0, 0);
            return Step::Wider(wide);
        }
        let rows = self.there;
        Step::Done {
            to: self.to,
            has: Has { wide, rows },
        }
    }

    /// Gives some blocks their second ones. What there are of writes until one is late are to be done.
    fn split(
        &mut self,
        file: &dyn File,
        table: &Rows,
        first: u64,
        writes: &mut Vec<Write>,
    ) -> Result<(), Late> {
        while writes.len() < STEP && self.split < self.wide {
            let to = self.split + self.wide;
            let mut rows = table.look(file, self.split, self.wide, <[_]>::to_vec)?;
            rows.retain(|row| slot(row.page, 2 * self.wide) == to && u64::from(row.batch) >= first);
            writes.push(table.shape.write(to, rows));
            self.split += 1;
        }
        Ok(())
    }

    /// Adds the next rows to their blocks, in the same way.
    fn add(
        &mut self,
        file: &dyn File,
        table: &Rows,
        first: u64,
        writes: &mut Vec<Write>,
    ) -> Result<(), Late> {
        let from = self.last.map_or(Bound::Unbounded, Bound::Excluded);
        let mut pages = self.rows.range((from, Bound::Unbounded)).peekable();
        while writes.len() < STEP
            && let Some((page, _)) = pages.peek()
        {
            let its = slot(page.0, self.wide);
            let mut rows = table.look(file, its, self.wide, <[_]>::to_vec)?;
            let mut new = Vec::new();
            while let Some((page, rows)) = pages.next_if(|next| slot(next.0.0, self.wide) == its) {
                self.last = Some(*page);
                new.extend(rows);
            }
            rows.retain(|row| slot(row.page, self.wide) == its);
            let before = rows.len() as u64;
            // A merge that didn't come to its end may have been here before.
            rows.retain(|old| !new.iter().any(|new: &Record| new.order() == old.order()));
            rows.append(&mut new);
            rows.retain(|row| u64::from(row.batch) >= first);
            rows.sort_unstable_by_key(Record::order);
            let gone = rows.drain(..rows.len().saturating_sub(ROWS));
            gone.for_each(|row| regret::thrown(Kind::Added, named(&row.key(), (0, 0))));
            self.there = (self.there + rows.len() as u64).saturating_sub(before);
            writes.push(table.shape.write(its, rows));
        }
        Ok(())
    }
}
