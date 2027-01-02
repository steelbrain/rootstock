//! Side tables, packed: some 1.6 bytes for a row instead of 16. macOS runs some 22 million different
//! instructions from its start to a desktop with a few apps, and each has a row.
//!
//! Most rows say one of few things: how long their code is, how much of it is before `commit`, and that their word and
//! map go on from the row before. `forms` has the most frequent ones, and a row is the number of one of them.
//!
//! Every fault, trap and interrupt in translated code asks for the row it is in. So a search goes over few, and by a table:
//! `forms::step`.

use alloc::vec;
use alloc::vec::Vec;

use unit::{MapId, Row};

use crate::reader::{Reader, Short, number, short, varint};

mod forms;
mod frequent;

pub use forms::{COUNT as FORMS, ONES as SHORT_FORMS};

use forms::{Form, MapIs, WordIs};

/// Rows in the order of their host offsets.
#[derive(Clone, Copy)]
pub struct Side<'a> {
    count: u32,
    /// Where the first begins.
    first: u32,
    /// Where each run of [`BLOCK`] rows but the first starts, so that a search reads one run alone: [`Start`].
    index: &'a [u8],
    /// Whether these have 12 bytes each and not 8: the code or the rows are too long.
    is_wide: bool,
    /// The rows. The first byte of each is the number of its form in [`forms`], or of a page of the less frequent ones, whose second byte is
    /// the number there, or one of these:
    /// - [`RARE`]: the form itself follows, in 4 bytes.
    /// - [`WIDE`]: all that is in a row, in 16 bytes.
    ///
    /// Behind the form comes the number of the map in a byte if it is [`MapIs::Other`]. Then the word, as the distance from
    /// the one it would be in a byte if it is [`WordIs::Near`], or in 2 bytes if [`WordIs::Far`].
    bytes: &'a [u8],
}

const RARE: u8 = 254;
const WIDE: u8 = 255;

/// Beside the flags' tag in a wide row: [`Row::enter`].
const ENTER: u8 = 1 << 7;

/// Stands for `u16::MAX` in a byte for `commit`: the instruction may always be started again.
const NEVER: u8 = u8::MAX;

/// Every fault goes over half of so many, on average, and most of them are a byte each: a block is about half a line of the cache.
const BLOCK: usize = 32;

/// Where a row begins, and what the one before it leaves: the word behind its own, and its map.
#[derive(Clone, Copy, Default)]
struct Start {
    host: u32,
    at: u32,
    word: u16,
    map: u16,
}

impl Start {
    const LEN: usize = 8;
    const WIDE: usize = 12;

    const fn len(is_wide: bool) -> usize {
        if is_wide { Start::WIDE } else { Start::LEN }
    }

    /// Adds it to `to`: `host` and `at` in 4 bytes each if it is wide, and in 2 if not.
    fn pack(self, to: &mut Vec<u8>, is_wide: bool) {
        let len = Start::len(is_wide) / 2 - 2;
        to.extend(&self.host.to_le_bytes()[..len]);
        to.extend(&self.at.to_le_bytes()[..len]);
        to.extend(self.word.to_le_bytes());
        to.extend(self.map.to_le_bytes());
    }

    fn of(bytes: [u8; Start::LEN]) -> Start {
        Start {
            host: short(&bytes, 0).into(),
            at: short(&bytes, 2).into(),
            word: short(&bytes, 4),
            map: short(&bytes, 6),
        }
    }

    fn of_wide(bytes: &[u8; Start::WIDE]) -> Start {
        Start {
            host: number(bytes, 0),
            at: number(bytes, 4),
            word: short(bytes, 8),
            map: short(bytes, 10),
        }
    }
}

/// Packs rows one after the other, in the order of their host offsets. Every unit that is made goes through here, so it
/// has one branch that the rows' contents decide, and those that are rare.
pub struct Packer {
    first: u32,
    count: u32,
    index: Vec<Start>,
    /// The first `len` are the rows. Behind them are some to write to.
    bytes: Vec<u8>,
    len: usize,
    /// Behind all rows but the last.
    now: Start,
    last: Option<Row>,
}

/// The bytes of the largest row.
const MOST: usize = 16;

impl Packer {
    /// For about so many rows.
    pub fn new(rows: usize) -> Packer {
        Packer {
            first: 0,
            count: 0,
            index: Vec::with_capacity(rows / BLOCK),
            bytes: vec![0; rows * 2 + MOST],
            len: 0,
            now: Start::default(),
            last: None,
        }
    }

    pub fn add(&mut self, row: Row) {
        match self.last.replace(row) {
            Some(last) => self.pack(&last, row.host - last.host),
            None => (self.first, self.now.host) = (row.host, row.host),
        }
    }

    /// About how many bytes [`Packer::finish`] adds.
    pub const fn bytes(&self) -> usize {
        self.len + self.index.len() * Start::LEN
    }

    /// [`Packer::add`] for each.
    pub fn add_all(&mut self, rows: &[Row]) {
        let [first, .., last] = rows else {
            rows.iter().for_each(|row| self.add(*row));
            return;
        };
        self.add(*first);
        for rows in rows.array_windows() {
            let [row, next] = rows;
            self.pack(row, next.host - row.host);
        }
        self.last = Some(*last);
    }

    /// Adds the rows of a table whose code begins `further` behind. `maps` has the numbers that its maps have here. Most rows
    /// say nothing that depends on it, and are the same byte here.
    pub fn append(&mut self, side: Side<'_>, further: u32, maps: &[MapId]) {
        let moved = |row: Row| Row {
            host: row.host + further,
            map: row.map.index().map_or(MapId::PLAN, |index| maps[index]),
            ..row
        };
        let mut bytes = side.bytes;
        let mut now = side.start(0).unwrap_or_default();
        let Some(first) = unpack(&mut bytes, &mut now) else {
            return;
        };
        self.add(moved(first));
        while let Some((&number, rest)) = bytes.split_first() {
            // What follows says all that its place and the row before leave open.
            if let Some(last) = self.last.take() {
                self.pack(&last, now.host + further - last.host);
            }
            let step = forms::step(number);
            // The last row takes what lies behind it, so it is one that `add` gets.
            if step.is_plain && !rest.is_empty() {
                bytes = rest;
                now.host += u32::from(step.own);
                now.word = now.word.wrapping_add(step.word.into());
                now.map &= step.map;
                self.index_next();
                self.put(number.into(), 1);
                self.now.host = now.host + further;
                self.now.word = now.word;
                self.now.map &= step.map;
            } else if let Some(row) = unpack(&mut bytes, &mut now) {
                self.last = Some(moved(row));
            } else {
                return;
            }
        }
    }

    /// Before each row: where it begins, if it is the first of a block.
    fn index_next(&mut self) {
        if (self.count as usize).is_multiple_of(BLOCK) && self.count > 0 {
            self.now.at = self.len as u32;
            self.index.push(self.now);
        }
        self.count += 1;
    }

    /// Adds a row whose code is `own` bytes.
    #[inline(always)]
    fn pack(&mut self, row: &Row, own: u32) {
        self.now.host = row.host;
        self.index_next();
        let state = forms::state(row.flags);
        // What has a byte for it, or 3 bits, and `u16::MAX` is `NEVER`. All at once, as nearly none of it is ever too much.
        let largest = own
            | u32::from(row.map.0)
            | row.word >> 8
            | u32::from(row.commit.wrapping_add(1))
            | state << 5;
        if largest > 255 {
            let [first, second] = wide(row, own);
            self.put(first, 8);
            self.put(second, 8);
        } else {
            let its =
                own | u32::from(row.commit as u8) << 8 | u32::from(row.len) << 16 | state << 24;
            let (bytes, len) = self.now.code(row, its);
            self.put(bytes, len);
        }
        self.now.host = row.host + own;
        self.now.word = behind(row);
        self.now.map = row.map.0;
    }

    /// Adds the first `len` bytes of `value`. What it writes behind them does no harm: the next one goes over it.
    #[inline(always)]
    fn put(&mut self, value: u64, len: usize) {
        if let Some(to) = self.bytes.get_mut(self.len..self.len.wrapping_add(8)) {
            to.copy_from_slice(&value.to_le_bytes());
        } else {
            self.grow(value);
        }
        self.len += len;
    }

    /// [`Packer::put`], where that has no room.
    #[cold]
    fn grow(&mut self, value: u64) {
        self.bytes.resize(2 * self.len + MOST, 0);
        self.bytes[self.len..][..8].copy_from_slice(&value.to_le_bytes());
    }

    /// Adds the table to `to`.
    pub fn finish(mut self, to: &mut Vec<u8>) {
        if let Some(last) = self.last.take() {
            // Where the last one ends is nobody's question, so it gets what most have.
            let own = match last.commit {
                u16::MAX => 4,
                0 => 5,
                commit => commit.into(),
            };
            self.pack(&last, own);
        }
        // The last one has the largest of both.
        let last = self.index.last().map_or(0, |last| last.host.max(last.at));
        let is_wide = last > u16::MAX.into();
        varint(to, self.count << 1 | u32::from(is_wide));
        varint(to, self.first);
        varint(to, self.len as u32);
        for start in self.index {
            start.pack(to, is_wide);
        }
        to.extend(&self.bytes[..self.len]);
    }
}

impl Start {
    /// The bytes for a row that begins here, and how many. `its` is what its form has of the row alone.
    #[inline(always)]
    fn code(&self, row: &Row, its: u32) -> (u64, usize) {
        let is_odd = |is_again| u32::from(row.enter != forms::enters(row.commit, is_again)) << 31;
        // Two of three rows go on from the one before, and that takes less than half.
        if row.word ^ u32::from(self.word) | u32::from(row.map.0 ^ self.map) == 0 {
            let form = its | is_odd(false);
            return forms::begins(form);
        }
        let map = u32::from(row.map.0);
        let is_new = u32::from(map != self.map.into());
        let is_other = is_new & u32::from(map != 0);
        let map_is = is_new + is_other;
        // The words that it is ahead, or 65,536 more.
        let ahead = row.word.wrapping_sub(self.word.into());
        let is_far = u32::from(ahead.wrapping_add(128) > 255);
        let is_away = u32::from(ahead.wrapping_add(1) > 1);
        let word_is = is_away + is_far + u32::from(ahead != 0);
        let form = its | (map_is << 3 | word_is << 5) << 24 | is_odd(ahead == u32::MAX);
        let (first, len) = forms::begins(form);
        // What follows the form: the map's number, and the word or how far ahead it is.
        let word = if is_far == 0 { ahead & 255 } else { row.word };
        let more = (map * is_other) | ((word * is_away) << (8 * is_other));
        let follows = (is_other + is_away + is_far) as usize;
        (first | u64::from(more) << (8 * len), len + follows)
    }
}

/// The word behind a row's own. No page has 65,536 of them.
const fn behind(row: &Row) -> u16 {
    (row.word as u16).wrapping_add(row.len as u16)
}

/// All that is in a row, behind [`WIDE`].
#[cold]
fn wide(row: &Row, own: u32) -> [u64; 2] {
    let (tag, value) = forms::flags_code(row.flags);
    let tag = if row.enter { tag | ENTER } else { tag };
    let first = u32::from_le_bytes([WIDE, row.len, tag, value]);
    [
        u64::from(first) | u64::from(own) << 32,
        u64::from(row.word) | u64::from(row.commit) << 32 | u64::from(row.map.0) << 48,
    ]
}

impl<'a> Side<'a> {
    pub fn read(read: &mut Reader<'a>) -> Result<Side<'a>, Short> {
        let (count, first, len) = (read.varint()?, read.varint()?, read.varint()?);
        let (count, is_wide) = (count >> 1, count & 1 != 0);
        let index = (count as usize).div_ceil(BLOCK).saturating_sub(1);
        let index = read.bytes(index.checked_mul(Start::len(is_wide)).ok_or(Short)?)?;
        Ok(Side {
            count,
            first,
            index,
            is_wide,
            bytes: read.bytes(len as usize)?,
        })
    }

    /// The bytes of the rows, and of where some of them start.
    pub fn parts(self) -> [usize; 2] {
        [self.bytes.len(), self.index.len()]
    }

    /// The row that holds the host offset `host`: what [`unit::locate`] finds in the rows. Every fault asks, so it goes over
    /// the rows before it without unpacking them.
    pub fn locate(self, host: u32) -> Option<Row> {
        if host < self.first {
            return None;
        }
        let (mut bytes, mut now) = self.block(self.block_of(host));
        let mut last = (bytes, now);
        while let Some((&number, rest)) = bytes.split_first() {
            last = (bytes, now);
            let step = forms::step(number);
            let end = now.host + u32::from(step.own);
            if step.is_plain && end <= host {
                bytes = rest;
                now.host = end;
                now.word = now.word.wrapping_add(step.word.into());
                now.map &= step.map;
            } else {
                unpack(&mut bytes, &mut now)?;
                if now.host > host {
                    break;
                }
            }
        }
        // Behind the last one's bytes the code is still its.
        let (mut bytes, mut now) = last;
        unpack(&mut bytes, &mut now)
    }

    /// The first row that starts behind `host`.
    pub fn behind(self, host: u32) -> Option<Row> {
        let block = self.block_of(host);
        let mut rows = self.run(block).chain(self.run(block + 1));
        rows.find(|row| row.host > host)
    }

    pub fn count(self) -> usize {
        self.count as usize
    }

    /// What each row says beside numbers of its own, as `Form::of` reads it, and how many bytes that takes. `None`: more than a form can say. For
    /// whoever counts which are frequent, and how many rows are.
    pub fn forms(self) -> impl Iterator<Item = (Option<[u8; 4]>, usize)> + use<'a> {
        let blocks = self.index.len() / Start::len(self.is_wide);
        (0..=blocks).flat_map(move |block| {
            let (mut bytes, mut now) = self.block(block);
            core::iter::from_fn(move || {
                let row = bytes;
                unpack(&mut bytes, &mut now)?;
                Some(match *row {
                    [WIDE, ..] => (None, 16),
                    [RARE, a, b, c, d, ..] => (Some([a, b, c, d]), 5),
                    [first, second, ..] if usize::from(first) >= forms::ONES => {
                        (forms::code(forms::far(first, second)), 2)
                    }
                    [number, ..] => (forms::code(number.into()), 1),
                    [] => return None,
                })
            })
        })
    }

    /// The row in which a vCPU may go on with this word, in the code from `host` on, where a unit is entered at an earlier one. It
    /// ends at the first later word, as a unit has most of its words in order: whom that leaves without one asks [`Side::way_in_any`].
    pub fn way_in(self, host: u32, word: u32) -> Option<Row> {
        /// A unit has fewer. Behind it there may be others: a page's from the file are one.
        const MOST: usize = 2048;
        let blocks = self.block_of(host)..=self.index.len() / Start::len(self.is_wide);
        let rows = blocks.flat_map(|block| self.run(block));
        let ways = rows
            .skip_while(|row| row.host < host)
            .take(MOST)
            .filter(|row| row.enter);
        ways.take_while(|row| row.word <= word)
            .find(|row| row.word == word)
    }

    /// The same among all rows. A unit goes on where a jump leads, so a word can be behind a later one. A page of units from the file has thousands of rows, so those of other words are gone over without unpacking
    /// them.
    pub fn way_in_any(self, word: u32) -> Option<Row> {
        let (mut bytes, mut now) = (self.bytes, self.start(0)?);
        while let Some((&number, rest)) = bytes.split_first() {
            let step = forms::step(number);
            // Its word is this one or the one before.
            let is_other = u32::from(now.word).wrapping_sub(word) > 1;
            if step.is_plain && is_other {
                bytes = rest;
                now.host = now.host.wrapping_add(step.own.into());
                now.word = now.word.wrapping_add(step.word.into());
                now.map &= step.map;
                continue;
            }
            let row = unpack(&mut bytes, &mut now)?;
            if row.word == word && row.enter {
                return Some(row);
            }
        }
        None
    }

    pub fn rows(self) -> impl Iterator<Item = Row> + use<'a> {
        let blocks = self.index.len() / Start::len(self.is_wide);
        (0..=blocks).flat_map(move |block| self.run(block))
    }

    /// The last block that starts no later, or the first.
    fn block_of(self, host: u32) -> usize {
        if self.is_wide {
            let starts = self.index.as_chunks::<{ Start::WIDE }>().0;
            starts.partition_point(|start| number(start, 0) <= host)
        } else {
            let starts = self.index.as_chunks::<{ Start::LEN }>().0;
            starts.partition_point(|start| u32::from(short(start, 0)) <= host)
        }
    }

    /// Where a block starts. `None`: there is none.
    fn start(self, block: usize) -> Option<Start> {
        match block.checked_sub(1) {
            None => Some(Start {
                host: self.first,
                ..Start::default()
            }),
            Some(before) if self.is_wide => {
                self.index.as_chunks().0.get(before).map(Start::of_wide)
            }
            Some(before) => self.index.as_chunks().0.get(before).copied().map(Start::of),
        }
    }

    /// The bytes of a block, and what is known before them; none if there is no such block.
    fn block(self, block: usize) -> (&'a [u8], Start) {
        let Some(start) = self.start(block) else {
            return (&[], Start::default());
        };
        let end = self.start(block + 1).map(|next| next.at as usize);
        let end = end.unwrap_or(self.bytes.len());
        let bytes = self.bytes.get(start.at as usize..end);
        (bytes.unwrap_or_default(), start)
    }

    /// The rows of a block.
    fn run(self, block: usize) -> impl Iterator<Item = Row> + use<'a> {
        let (mut bytes, mut now) = self.block(block);
        core::iter::from_fn(move || unpack(&mut bytes, &mut now))
    }
}

/// Takes a row off `bytes`, and goes on to the next one.
fn unpack(bytes: &mut &[u8], now: &mut Start) -> Option<Row> {
    fn take<const N: usize>(bytes: &mut &[u8]) -> Option<[u8; N]> {
        let (these, rest) = bytes.split_first_chunk()?;
        *bytes = rest;
        Some(*these)
    }
    let [first] = take(bytes)?;
    let (row, own) = if first == WIDE {
        let [len, tag, value] = take(bytes)?;
        let own = u32::from_le_bytes(take(bytes)?);
        let row = Row {
            host: now.host,
            word: u32::from_le_bytes(take(bytes)?),
            len,
            flags: forms::flags_of(tag & !ENTER, value)?,
            commit: u16::from_le_bytes(take(bytes)?),
            map: MapId(u16::from_le_bytes(take(bytes)?)),
            enter: tag & ENTER != 0,
        };
        (row, own)
    } else {
        let form = match first {
            RARE => Form::of(take(bytes)?)?,
            number if usize::from(number) < forms::ONES => Form::with(number.into())?,
            page => {
                let [number] = take(bytes)?;
                Form::with(forms::far(page, number))?
            }
        };
        let map = match form.map {
            MapIs::Same => now.map,
            MapIs::Plan => 0,
            MapIs::Other => take::<1>(bytes)?[0].into(),
        };
        let word = match form.word {
            WordIs::Next => now.word,
            WordIs::Again => now.word.wrapping_sub(1),
            WordIs::Near => {
                let [away] = take(bytes)?;
                now.word.wrapping_add_signed(away.cast_signed().into())
            }
            WordIs::Far => u16::from_le_bytes(take(bytes)?),
        };
        let commit = match form.commit {
            NEVER => u16::MAX,
            commit => commit.into(),
        };
        let row = Row {
            host: now.host,
            word: word.into(),
            len: form.len,
            flags: form.flags,
            map: MapId(map),
            commit,
            enter: forms::enters(commit, form.word == WordIs::Again) != form.is_odd,
        };
        (row, form.own.into())
    };
    now.host = now.host.wrapping_add(own);
    now.word = behind(&row);
    now.map = row.map.0;
    Some(row)
}

#[cfg(test)]
mod tests {
    use unit::{FlagsAt, HostFlags, locate};

    use super::*;

    /// A row for each instruction, `odd` of 256 of them out of the ordinary.
    fn rows(count: u32, odd: u32) -> Vec<Row> {
        let mut random = 0x2545_f491_u32;
        let mut below = |n: u32| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            (random >> 8) % n
        };
        let (mut host, mut word) = (below(4), 0);
        let mut rows = Vec::new();
        for _ in 0..count {
            let strange = below(256) < odd;
            let flags = match below(3) {
                0 => FlagsAt::Saved,
                1 => FlagsAt::Borrow,
                _ if strange => FlagsAt::SavedAnd(HostFlags(below(256) as u8)),
                _ => FlagsAt::Logic,
            };
            let len = 1 + below(2) as u8;
            let map = MapId(if strange { below(300) as u16 } else { 0 });
            let commit = match below(4) {
                0 => u16::MAX,
                1 => 250 + below(8) as u16,
                _ => below(if strange { 65536 } else { 16 }) as u16,
            };
            rows.push(Row {
                host,
                word,
                len,
                flags,
                map,
                commit,
                enter: if strange {
                    below(2) == 0
                } else {
                    forms::enters(commit, false)
                },
            });
            host += 1 + match below(16) {
                0 => 60 + below(6),
                1 if strange => 250 + below(10),
                _ => below(if strange { 2000 } else { 24 }),
            };
            // Code that is put behind the rest is ordinary but for its place.
            word = if strange || odd > 0 && below(8) == 0 {
                below(4096)
            } else {
                word + u32::from(len)
            };
        }
        rows
    }

    fn packed(rows: &[Row]) -> Vec<u8> {
        let (mut bytes, mut one_by_one) = (Vec::new(), Vec::new());
        let [mut packer, mut other] = [rows.len(), 0].map(Packer::new);
        packer.add_all(rows);
        packer.finish(&mut bytes);
        rows.iter().for_each(|row| other.add(*row));
        other.finish(&mut one_by_one);
        assert!(bytes == one_by_one, "{} rows at once", rows.len());
        bytes
    }

    #[test]
    fn a_packed_table_finds_what_the_rows_say() {
        for (count, odd) in [
            (0, 0),
            (1, 0),
            (64, 0),
            (65, 9),
            (3000, 0),
            (3000, 20),
            (3000, 256),
        ] {
            let rows = rows(count, odd);
            let bytes = packed(&rows);
            let side = Side::read(&mut Reader(&bytes)).unwrap();
            assert!(side.rows().eq(rows.iter().copied()));
            // What a row holds changes at its edges alone.
            let edges = rows
                .iter()
                .flat_map(|row| [row.host.saturating_sub(1), row.host, row.host + 1]);
            for host in edges.chain([0, u32::MAX]) {
                assert_eq!(
                    side.locate(host),
                    locate(&rows, host).copied(),
                    "{host} of {count}"
                );
            }
        }
    }

    #[test]
    fn tables_put_together_are_as_if_their_rows_had_been_packed_as_one() {
        for odd in [0, 20, 256] {
            for lens in [&[1, 1, 2, 0, 1][..], &[17, 3, 200, 64], &[1000, 1000]] {
                // What was map 1 is map 2, and so on.
                let maps: Vec<MapId> = (2..400).map(MapId).collect();
                let (mut all, mut joined) = (Vec::new(), Packer::new(9));
                let mut further = 0;
                for &len in lens {
                    let mut part = rows(len, odd);
                    let bytes = packed(&part);
                    let side = Side::read(&mut Reader(&bytes)).unwrap();
                    joined.append(side, further, &maps);
                    let end = part.last().map_or(0, |row| row.host + 90);
                    for row in &mut part {
                        row.host += further;
                        row.map = row.map.index().map_or(MapId::PLAN, |index| maps[index]);
                    }
                    all.extend(part);
                    further += end;
                }
                let mut bytes = Vec::new();
                joined.finish(&mut bytes);
                assert!(bytes == packed(&all), "{odd} odd ones of {lens:?}");
            }
        }
    }

    #[test]
    fn the_row_behind_is_the_next_one() {
        for (count, odd) in [(0, 0), (1, 0), (64, 0), (65, 9), (3000, 20)] {
            let rows = rows(count, odd);
            let bytes = packed(&rows);
            let side = Side::read(&mut Reader(&bytes)).unwrap();
            assert!(side.rows().eq(rows.iter().copied()));
            let mut host = None;
            for &row in &rows {
                let before = host.replace(row.host);
                let found = before.map_or_else(
                    || (row.host > 0).then(|| side.behind(0)).flatten(),
                    |before| side.behind(before),
                );
                assert!(found == Some(row) || before.is_none() && row.host == 0);
            }
            assert_eq!(side.behind(host.unwrap_or(u32::MAX)), None);
        }
    }

    #[test]
    fn a_way_in_behind_a_later_word_is_found_among_all_rows() {
        let mut rows = rows(300, 0);
        for (row, word) in rows
            .iter_mut()
            .zip([0..100, 200..300, 100..200].into_iter().flatten())
        {
            (row.word, row.enter) = (word, word != 150);
        }
        let bytes = packed(&rows);
        let side = Side::read(&mut Reader(&bytes)).unwrap();
        let first = rows[0].host;
        assert_eq!(side.way_in(first, 60), Some(rows[60]));
        assert_eq!(side.way_in(first, 160), None);
        assert_eq!(side.way_in_any(160), Some(rows[260]));
        // Nobody may go on there.
        assert_eq!(side.way_in_any(150), None);
        assert_eq!(side.way_in_any(300), None);
        // As to go through all rows.
        for odd in [0, 9, 100] {
            let rows = self::rows(3000, odd);
            let bytes = packed(&rows);
            let side = Side::read(&mut Reader(&bytes)).unwrap();
            for word in 0..5000 {
                let found = rows.iter().find(|row| row.word == word && row.enter);
                assert_eq!(side.way_in_any(word), found.copied());
            }
        }
    }

    #[test]
    fn each_form_of_the_table_takes_one_byte_or_two_and_comes_back() {
        let row = |host, word, map| Row {
            host,
            word,
            len: 1,
            flags: FlagsAt::Saved,
            map: MapId(map),
            commit: u16::MAX,
            enter: true,
        };
        for place in 0..FORMS {
            let code = forms::code(place).unwrap();
            let form = Form::of(code).unwrap();
            let commit = match form.commit {
                NEVER => u16::MAX,
                commit => commit.into(),
            };
            let its = Row {
                word: match form.word {
                    WordIs::Next => 1001,
                    WordIs::Again => 1000,
                    WordIs::Near => 990,
                    WordIs::Far => 3000,
                },
                map: MapId(match form.map {
                    MapIs::Same => 7,
                    MapIs::Plan => 0,
                    MapIs::Other => 200,
                }),
                len: form.len,
                flags: form.flags,
                commit,
                enter: forms::enters(commit, form.word == WordIs::Again) != form.is_odd,
                ..row(4, 0, 0)
            };
            let rows = [row(0, 1000, 7), its, row(4 + u32::from(form.own), 5, 0)];
            let bytes = packed(&rows);
            let side = Side::read(&mut Reader(&bytes)).unwrap();
            assert!(side.rows().eq(rows), "{place}: {form:?}");
            let its = side.forms().nth(1);
            let len = if place < SHORT_FORMS { 1 } else { 2 };
            assert_eq!(its, Some((Some(code), len)), "{place}");
        }
    }

    #[test]
    fn an_ordinary_row_takes_a_byte_and_a_quarter_of_one_for_the_index() {
        let mut rows = rows(4096, 0);
        for (row, host) in rows.iter_mut().zip((0..).step_by(4)) {
            (row.host, row.commit, row.flags) = (host, 4, FlagsAt::Saved);
            (row.len, row.enter) = (1, true);
        }
        for (row, word) in rows.iter_mut().zip(0..) {
            row.word = word;
        }
        let size = packed(&rows).len();
        assert!(size < 4096 * 13 / 10, "{size} bytes");
    }
}
