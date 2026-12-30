//! Where batches lie in the file: one behind the other, round and round. When there is no room left the oldest go, so a full file is
//! never given up as a whole.
//!
//! A place is a number of blocks of [`ALIGN`] bytes that goes on for ever; where it lies in the file is what is left of it by the
//! ring's length. A batch says at which place it is, so one that was there a round before is not taken for one that is there now.
//!
//! The first two blocks of the file have a head each, written in turns. The one with the higher number says between which places
//! there may be batches. It says a little more than there are, so not every batch needs another head: only a run that ends says it exactly.
//! Between them and the ring is the [`table`](super::table).

use core::mem::replace;
use core::ops::Range;

use super::ends::Ends;
use super::sums::sum;
use super::table::{Has, Shape};
use super::{ALIGN, Differs, File, IDENTITY, TRANSLATOR, Translator, translator};
use image::reader::{Reader, Short};

/// A head starts with this. Its last byte is the version of the form.
const MAGIC: [u8; 8] = *b"rootrng\x04";
const HEADS: u64 = 2;
/// Magic, nine numbers, the identity of the units that were written last, and a sum of these.
const HEAD: usize = 8 + 8 * 9 + IDENTITY + 8;
/// Behind that, where the newest [`Listing`](super::Listing) is, plus one, and a sum of both. A monitor that knows nothing of it doesn't look there.
const LISTED: usize = 8 + 8;
/// And behind that the [`Old`] ones, with a sum of its own as well.
const OLD: usize = TRANSLATOR + 8 + 8;
/// The [`Ends`] of the last runs, and their sum.
const ENDS: usize = Ends::LEN + 8;
const ALL: usize = HEAD + LISTED + OLD + ENDS;
pub type Head = [u8; ALL];
/// Where the heads are in the file.
pub const AT: [usize; HEADS as usize] = [0, ALIGN];
/// So many blocks behind the last batch the head says that there may be more: 2 MiB. A start looks at each for one.
const AHEAD: u64 = 512;
/// A file with fewer blocks is not used.
const FEWEST: u64 = 16;
/// The highest place, as records have 32 bits for it. By then 16 TiB were written, and the file begins anew.
const LAST: u64 = 1 << 32;

/// The bytes of a head without what stands behind it.
#[cfg(test)]
pub(super) const fn head_len() -> usize {
    HEAD
}

/// What is known of the translators that wrote units before the one of now.
#[derive(Clone, Copy)]
struct Old {
    /// The last one before it.
    before: Translator,
    /// Before this place there is nothing any more of any other but these two.
    parted: u64,
}

pub(super) struct Ring {
    blocks: Blocks,
    /// The oldest batch that is still there, and the place behind the newest.
    first: u64,
    end: u64,
    /// The head says that batches lie before this.
    told: u64,
    /// That of the head that counts.
    number: u64,
    /// The table has the rows of all batches before this.
    merged: u64,
    /// The newest list of the batches before it.
    listed: Option<u64>,
    has: Has,
    /// The number of this start: one more than that of any that has written a head. This one has written none yet.
    start: u32,
    is_new: bool,
    /// For which identity units go there, or went.
    by: [u8; IDENTITY],
    /// `None`: there was no other, or a monitor has written since that knows nothing of this.
    old: Option<Old>,
    ends: Ends,
    /// This run has one among them, and the newest head doesn't say what that is now.
    has_ended: bool,
    is_untold: bool,
    shape: Shape,
}

/// Which blocks of the file a ring has: from where on, and how many. 0: nothing is written.
#[derive(Clone, Copy)]
pub(super) struct Blocks(u64, u64);

impl Blocks {
    /// Where a place lies in the file.
    pub(super) const fn at(self, place: u64) -> usize {
        // Without blocks nobody has a place.
        let blocks = if self.1 == 0 { 1 } else { self.1 };
        (self.0 + place % blocks) as usize * ALIGN
    }

    /// How many blocks follow a place before the ring begins again.
    pub(super) const fn behind(self, place: u64) -> u64 {
        if self.1 == 0 {
            0
        } else {
            self.1 - place % self.1
        }
    }

    /// Where these places lie in the file, in one piece or two. They are no more than the ring has.
    pub(super) fn pieces(self, places: Range<u64>) -> [Range<usize>; 2] {
        let all = places.end - places.start;
        let one = all.min(self.behind(places.start));
        let piece = |place: u64, blocks: u64| {
            let at = self.at(place);
            at..at + blocks as usize * ALIGN
        };
        [
            piece(places.start, one),
            piece(places.start + one, all - one),
        ]
    }
}

/// What a batch gets.
pub(super) struct Placed {
    pub(super) place: u64,
    /// The head to write before it, and where, if it needs one.
    pub(super) head: Option<(usize, Head)>,
}

impl Ring {
    /// Reads the heads of a file. False: there is nothing in it that counts, and all of it may be given back.
    pub(super) fn open(file: &dyn File) -> (Ring, bool) {
        let all = (file.size() / ALIGN) as u64;
        let heads = (0..HEADS).filter_map(|slot| Ring::read(file, slot as usize * ALIGN).ok());
        let is_sound = |ring: &Ring| {
            let Blocks(from, blocks) = ring.blocks;
            let used = ring.told.checked_sub(ring.first);
            blocks >= FEWEST
                && blocks <= all
                && from + blocks <= all
                && used.is_some_and(|used| used <= blocks)
                && ring.told < LAST - blocks
                // The file may have grown, but not so much that the table is too small by far.
                && Shape::new(HEADS, all).blocks() <= 2 * ring.shape.blocks()
        };
        if let Some(mut ring) = heads.filter(is_sound).max_by_key(|ring| ring.number) {
            // It grows with the file as long as it has not gone round.
            let Blocks(from, blocks) = &mut ring.blocks;
            if ring.told <= *blocks {
                *blocks = all - *from;
            }
            ring.start = ring.start.saturating_add(1);
            return (ring, true);
        }
        let shape = Shape::new(HEADS, all);
        let blocks = all.saturating_sub(shape.end());
        let new = Ring {
            blocks: Blocks(shape.end(), if blocks < FEWEST { 0 } else { blocks }),
            first: 0,
            end: 0,
            told: 0,
            number: 0,
            merged: 0,
            listed: None,
            has: Has::default(),
            start: 1,
            is_new: true,
            by: [0; IDENTITY],
            old: None,
            ends: Ends::default(),
            has_ended: false,
            is_untold: false,
            shape,
        };
        (new, false)
    }

    fn read(file: &dyn File, at: usize) -> Result<Ring, Short> {
        let mut all = [0; ALL];
        if file.size() < at + all.len() || !file.read(at, &mut all) {
            return Err(Short);
        }
        Ring::of(at, &all)
    }

    /// The ends that the newer of two heads has.
    pub(super) fn newest(heads: [&Head; 2]) -> Option<Ends> {
        let heads = AT.into_iter().zip(heads);
        let heads = heads.filter_map(|(at, head)| Ring::of(at, head).ok());
        heads.max_by_key(|ring| ring.number).map(|ring| ring.ends)
    }

    fn of(at: usize, all: &Head) -> Result<Ring, Short> {
        let (head, behind) = all.split_at(HEAD);
        let mut read = Reader(head);
        if read.array()? != MAGIC
            || sum(at as u64, &head[..HEAD - 8]).to_le_bytes() != head[HEAD - 8..]
        {
            return Err(Short);
        }
        let mut number = || read.array().map(u64::from_le_bytes);
        let mut numbers = [0; 9];
        for its in &mut numbers {
            *its = number()?;
        }
        let [
            number,
            first,
            told,
            blocks,
            table,
            wide,
            rows,
            merged,
            start,
        ] = numbers;
        let shape = Shape::with(HEADS, table).ok_or(Short)?;
        let is_wide = wide == 0 || wide.is_power_of_two() && wide <= table;
        if !is_wide || blocks >> 48 != 0 {
            return Err(Short);
        }
        let mut behind = Reader(behind);
        let listed = u64::from_le_bytes(behind.array()?);
        let is_sound = behind.array()? == Ring::sum_behind(head, listed);
        let listed = listed.checked_sub(1).filter(|_| is_sound);
        let old = Old {
            before: behind.array()?,
            parted: u64::from_le_bytes(behind.array()?),
        };
        let is_sound = behind.array()? == Ring::sum_of_old(head, &old);
        let ends = Ends::read(&mut behind)?;
        let has_ends = behind.array()? == Ring::sum_of_ends(head, &ends);
        Ok(Ring {
            blocks: Blocks(shape.end(), blocks),
            first,
            end: first,
            told,
            number,
            merged,
            listed: listed.filter(|place| (first..told).contains(place)),
            has: Has { wide, rows },
            start: u32::try_from(start).map_err(|_| Short)?,
            is_new: true,
            by: read.array()?,
            old: is_sound.then_some(old),
            ends: if has_ends { ends } else { Ends::default() },
            has_ended: false,
            is_untold: false,
            shape,
        })
    }

    /// What stands behind a head that knows of others.
    fn sum_of_old(head: &[u8], Old { before, parted }: &Old) -> [u8; 8] {
        sum(sum(*parted, &head[HEAD - 8..HEAD]), before).to_le_bytes()
    }

    /// What stands behind a head that knows how runs ended.
    fn sum_of_ends(head: &[u8], ends: &Ends) -> [u8; 8] {
        let mut bytes = [0; Ends::LEN];
        for (to, byte) in bytes.iter_mut().zip(ends.bytes()) {
            *to = byte;
        }
        sum(sum(0, &head[HEAD - 8..HEAD]), &bytes).to_le_bytes()
    }

    /// The next head says so of this run, which has a machine of that size, and one is written at the run's end for it.
    pub(super) fn ended(&mut self, size: u64, end: u16) {
        self.ends.say(size, end, replace(&mut self.has_ended, true));
        self.is_untold = true;
    }

    /// What stands behind a head that says where a list is.
    fn sum_behind(head: &[u8], listed: u64) -> [u8; 8] {
        sum(sum(listed, &head[HEAD - 8..HEAD]), b"list").to_le_bytes()
    }

    pub(super) const fn start(&self) -> u32 {
        self.start
    }

    /// From now on units of this identity go there. In what it differs from that before.
    pub(super) fn taken_by(&mut self, identity: &[u8; IDENTITY]) -> Option<Differs> {
        let differs = Differs::of(&self.by, identity);
        let before = translator(&replace(&mut self.by, *identity));
        // Two machines with other CPUs have one translator, and each its units.
        if !self.is_empty() && before != translator(identity) {
            let parted = self.old.map_or(self.first, |old| old.parted);
            self.old = Some(Old { before, parted });
        }
        differs
    }

    /// Whether nothing was ever written.
    const fn is_empty(&self) -> bool {
        self.number == 0
    }

    /// The translators whose units stay, and from where on there may be some of others, all of them in the table, which may [go](Ring::part).
    /// `None`: that isn't known, or there is only one translator.
    pub(super) fn old(&self) -> Option<([Translator; 2], Range<u64>)> {
        let Old { before, parted } = self.old?;
        let places = parted.max(self.first)..self.merged.min(self.end);
        Some(([translator(&self.by), before], places))
    }

    /// Those are gone before this place. The next head says so.
    pub(super) fn part(&mut self, to: u64) {
        if let Some(old) = &mut self.old {
            old.parted = to;
        }
    }

    /// The head that says so now.
    pub(super) fn parted(&mut self) -> (usize, Head) {
        self.head(AHEAD)
    }

    pub(super) const fn shape(&self) -> Shape {
        self.shape
    }

    /// So many blocks of the table are in use. 0: it has nothing.
    pub(super) const fn wide(&self) -> u64 {
        self.has.wide
    }

    pub(super) const fn has(&self) -> Has {
        self.has
    }

    /// The table has this now, and with it the rows of all batches before a place. The head that says so.
    pub(super) fn merged(&mut self, to: u64, has: Has) -> (usize, Head) {
        (self.merged, self.has) = (self.merged.max(to), has);
        self.head(AHEAD)
    }

    /// The newest list of batches is there. The head that says so.
    pub(super) fn listed_at(&mut self, place: u64) -> (usize, Head) {
        self.listed = Some(place);
        self.head(AHEAD)
    }

    /// The newest list, if there is one.
    pub(super) const fn listed(&self) -> Option<u64> {
        self.listed
    }

    /// The head that says exactly how far the batches go, for a run that ends. `None` if the last one does, or there was none.
    pub(super) fn ends(&mut self) -> Option<(usize, Head)> {
        let has_ended = self.is_untold && !self.is_empty();
        if self.is_new {
            // The start may not have come as far as the batches do, for want of the disk or for one that is damaged, and the next one looks again.
            let head = has_ended.then(|| self.head(self.told.saturating_sub(self.end)));
            self.is_new = true;
            return head;
        }
        (self.told != self.end || has_ended).then(|| self.head(0))
    }

    pub(super) const fn blocks(&self) -> Blocks {
        self.blocks
    }

    pub(super) const fn first(&self) -> u64 {
        self.first
    }

    /// The places where there may be a batch at the start.
    pub(super) const fn places(&self) -> Range<u64> {
        self.first..self.told
    }

    /// Those where there may be one whose rows aren't in the table.
    pub(super) fn unmerged(&self) -> Range<u64> {
        self.merged.clamp(self.first, self.told)..self.told
    }

    /// The place behind the newest batch.
    pub(super) const fn end(&self) -> u64 {
        self.end
    }

    /// There is a batch up to this place.
    pub(super) fn reaches(&mut self, end: u64) {
        self.end = self.end.max(end);
    }

    /// How many blocks are free.
    pub(super) const fn free(&self) -> u64 {
        self.blocks.1 - (self.end - self.first)
    }

    /// The batches before this place go.
    pub(super) fn leave(&mut self, to: u64) {
        self.first = to.clamp(self.first, self.end);
    }

    /// Whether so much is free, or an eighth of the whole.
    pub(super) fn has_free(&self, blocks: u64) -> bool {
        self.free() >= blocks.min(self.blocks.1 / 8)
    }

    /// Has a batch of so many blocks go behind the newest. `None`: there isn't as much free.
    pub(super) fn place(&mut self, blocks: u64) -> Option<Placed> {
        if blocks == 0 || blocks > self.blocks.1 {
            return None;
        }
        let behind = self.blocks.behind(self.end);
        // It lies in one piece.
        let place = self.end + if behind < blocks { behind } else { 0 };
        let end = place + blocks;
        if end - self.first > self.blocks.1 || end > LAST {
            return None;
        }
        self.end = end;
        let head = (self.is_new || end > self.told).then(|| self.head(AHEAD));
        Some(Placed { place, head })
    }

    /// The next head, for what is there now and so many blocks more.
    fn head(&mut self, ahead: u64) -> (usize, Head) {
        self.number += 1;
        (self.is_new, self.is_untold) = (false, false);
        self.told = (self.end + ahead).min(self.first + self.blocks.1);
        let at = (self.number % HEADS) as usize * ALIGN;
        let mut head = [0; ALL];
        let numbers = [
            self.number,
            self.first,
            self.told,
            self.blocks.1,
            self.shape.blocks(),
            self.has.wide,
            self.has.rows,
            self.merged,
            self.start.into(),
        ];
        let numbers = numbers.iter().flat_map(|number| number.to_le_bytes());
        let all = MAGIC.into_iter().chain(numbers).chain(self.by);
        for (to, byte) in head.iter_mut().zip(all) {
            *to = byte;
        }
        let written = sum(at as u64, &head[..HEAD - 8]);
        head[HEAD - 8..HEAD].copy_from_slice(&written.to_le_bytes());
        let listed = self.listed.map_or(0, |place| place + 1);
        let its_sum = Ring::sum_behind(&head[..HEAD], listed);
        let old = self
            .old
            .map(|old| (old, Ring::sum_of_old(&head[..HEAD], &old)));
        let listed = listed.to_le_bytes().into_iter().chain(its_sum);
        let old = old.map(|(Old { before, parted }, its_sum)| {
            let all = before.into_iter().chain(parted.to_le_bytes());
            all.chain(its_sum)
        });
        // Without others zeros stand there, which are no sum of them.
        for (to, byte) in head[HEAD..]
            .iter_mut()
            .zip(listed.chain(old.into_iter().flatten()))
        {
            *to = byte;
        }
        let ends = self.ends.bytes();
        let ends = ends.chain(Ring::sum_of_ends(&head[..HEAD], &self.ends));
        for (to, byte) in head[HEAD + LISTED + OLD..].iter_mut().zip(ends) {
            *to = byte;
        }
        (at, head)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use super::super::Bytes;
    use super::*;

    const BLOCKS: u64 = 5000;

    /// One whose ring has so many blocks.
    fn empty(blocks: u64) -> Vec<u8> {
        let has = |all: &u64| *all == Shape::new(HEADS, *all).end() + blocks;
        let all = (blocks..).find(has).unwrap();
        vec![0; all as usize * ALIGN]
    }

    fn write(file: &mut [u8], placed: &Placed) {
        if let Some((at, head)) = &placed.head {
            file[*at..][..head.len()].copy_from_slice(head);
        }
    }

    #[test]
    fn batches_lie_behind_each_other_and_none_over_another_that_is_still_there() {
        let mut file = empty(BLOCKS);
        let (mut ring, had) = Ring::open(&Bytes(&file));
        assert!(!had);
        let mut there: Vec<(u64, u64)> = Vec::new();
        for n in 0..4000_u64 {
            let blocks = 1 + n * 7 % 40;
            let placed = loop {
                if let Some(placed) = ring.place(blocks) {
                    break placed;
                }
                let (place, blocks) = there.remove(0);
                ring.leave(place + blocks);
            };
            write(&mut file, &placed);
            let at = ring.blocks().at(placed.place);
            assert!(at + blocks as usize * ALIGN <= file.len(), "in one piece");
            for &(place, others) in &there {
                let other = ring.blocks().at(place);
                let apart =
                    at + blocks as usize * ALIGN <= other || other + others as usize * ALIGN <= at;
                assert!(apart, "{n}");
            }
            there.push((placed.place, blocks));
            // Whoever starts now looks at all of them, and not at much more.
            let (now, had) = Ring::open(&Bytes(&file));
            assert!(had);
            assert!(now.first() <= ring.first() && now.places().end >= ring.end());
            assert!(now.places().end - ring.end() <= AHEAD);
        }
        assert!(ring.end() > 10 * BLOCKS, "it went round");
        assert!(ring.free() < 100, "it is as good as full");
    }

    #[test]
    fn a_batch_lies_in_one_piece_and_what_is_left_before_it_goes_with_the_one_before() {
        let (mut ring, _) = Ring::open(&Bytes(&empty(20)));
        for _ in 0..2 {
            assert!(ring.place(8).is_some());
        }
        assert!(ring.place(8).is_none());
        ring.leave(8);
        assert_eq!(ring.free(), 12);
        // Four blocks are left over at the end.
        assert_eq!(ring.place(8).unwrap().place, 20);
        assert_eq!(ring.free(), 0);
        // Behind the two heads, a block of the filter and one of the table.
        let piece = |from: usize, to: usize| from * ALIGN..to * ALIGN;
        assert_eq!(ring.blocks().pieces(8..28), [piece(12, 24), piece(4, 12)]);
        ring.leave(24);
        assert_eq!(ring.free(), 16);
    }

    #[test]
    fn a_torn_head_leaves_the_one_before() {
        let mut file = empty(BLOCKS);
        let (mut ring, _) = Ring::open(&Bytes(&file));
        let first = ring.place(1).unwrap();
        write(&mut file, &first);
        let second = ring.place(AHEAD + 1).unwrap();
        write(&mut file, &second);
        let (at, _) = second.head.unwrap();
        assert_eq!(Ring::open(&Bytes(&file)).0.places().end, 2 + 2 * AHEAD);
        for byte in 0..HEAD {
            let mut torn = file.clone();
            torn[at + byte] ^= 1;
            let (ring, had) = Ring::open(&Bytes(&torn));
            assert!(had && ring.places().end == 1 + AHEAD, "byte {byte}");
        }
    }

    #[test]
    fn a_head_says_how_the_last_runs_ended_and_an_older_monitors_says_nothing_of_it() {
        let mut file = empty(100);
        let ends = |file: &[u8]| {
            let heads = AT.map(|at| file[at..].first_chunk().unwrap());
            Ends::in_heads(heads)
        };
        for run in 1..=6 {
            let (mut ring, _) = Ring::open(&Bytes(&file));
            write(&mut file, &ring.place(1).unwrap());
            for end in [900, 100 * run] {
                ring.ended(7, end);
            }
            let (at, head) = ring.ends().unwrap();
            file[at..][..head.len()].copy_from_slice(&head);
            assert!(ring.ends().is_none(), "it is said");
        }
        let all = |ends: Ends, size| ends.of(size).collect::<Vec<_>>();
        assert_eq!(all(ends(&file), 7), [600, 500, 400, 300]);
        assert_eq!(all(ends(&file), 8), [], "a machine of another size");
        // A run that writes nothing says it as well. That of a machine of another size begins anew.
        let (mut ring, _) = Ring::open(&Bytes(&file));
        assert!(ring.ends().is_none(), "nothing is new");
        // Nor does it lose the batches that this start couldn't read.
        let places = ring.places();
        assert!(ring.end() < places.end);
        ring.ended(8, 70);
        let (at, head) = ring.ends().unwrap();
        for byte in HEAD + LISTED + OLD..ALL {
            let mut wrong = file.clone();
            wrong[at..][..head.len()].copy_from_slice(&head);
            wrong[at + byte] ^= 1;
            assert_eq!(ends(&wrong), Ends::default(), "byte {byte}");
            assert!(Ring::open(&Bytes(&wrong)).1, "nothing else is lost");
        }
        file[at..][..head.len()].copy_from_slice(&head);
        assert_eq!(all(ends(&file), 8), [70]);
        assert_eq!(Ring::open(&Bytes(&file)).0.places(), places);
        // An older monitor's has zeros there.
        file[at + HEAD + LISTED + OLD..][..ENDS].fill(0);
        assert_eq!(ends(&file), Ends::default());
        assert_eq!(ends(&empty(100)), Ends::default());
    }

    #[test]
    fn a_file_that_gets_longer_has_more_room_until_it_has_gone_round_once() {
        let mut file = empty(100);
        let (mut ring, _) = Ring::open(&Bytes(&file));
        write(&mut file, &ring.place(10).unwrap());
        file.resize(file.len() + 100 * ALIGN, 0);
        let (mut ring, _) = Ring::open(&Bytes(&file));
        ring.reaches(10);
        assert_eq!(ring.free(), 190);
        // Behind two heads, a block of the filter and two of the table.
        assert_eq!((ring.blocks().at(9), ring.start()), (14 * ALIGN, 2));
        // Shorter than what it says: it can't be right.
        file.truncate(empty(50).len());
        assert!(!Ring::open(&Bytes(&file)).1);
        assert_eq!(
            Ring::open(&Bytes(&file[..9 * ALIGN]))
                .0
                .place(1)
                .map(|_| ()),
            None
        );
    }
}
