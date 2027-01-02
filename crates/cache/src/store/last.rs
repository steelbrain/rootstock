//! What a run wants of the file in its first minute, noted for the next one, which has the host read it ahead: a start of macOS wants some
//! 1.5 GiB, from all over the file, and nearly all of that is what the start before it wanted. A vCPU that comes to a page of code the host
//! doesn't have in memory waits for the disk or makes its units again.
//!
//! What a start wants doesn't grow with the file, so the note tells it by pieces of 64 KiB, and the table's blocks one by one. In a file of
//! 8 GiB a login's 1.5 GiB lie in every MiB of it: whole MiB in the file's order would fill all the memory there is for this with the oldest
//! part. And it tells first what was wanted first, so that a slow disk brings that first. By more turns than two, a file system that reads
//! whole extents to check their sums reads each of them again in every turn: seven took 2.5 to 5 s for what one did in 0.3 to 0.9.
//!
//! A machine that goes on from a state wants other parts than one that is switched on, and has a note of its own: with one for both, a minute in
//! which nobody used a machine that went on would be all that is read ahead for the next login.
//!
//! The note is a [`Profile`] of a page that no code has.

use alloc::vec::Vec;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use super::{ALIGN, PageDigest, Profile};
use image::reader::{Reader, Short, varint};

/// What is noted of the units: a piece of the file like this has or hasn't been wanted. A quarter of it would ask for a quarter less, in twice
/// as many pieces.
const PIECE: usize = 1 << 16;
/// Blocks of the table so near each other are read with those between them.
const NEAR: usize = 4;
/// What the first of [`TURNS`] turns brings, about what a login wants in five seconds. The other has the rest.
const FIRST: u64 = 256 << 20;
const TURNS: u64 = 2;
/// Bits for the turn of each piece, 0 if it wasn't wanted.
const BITS: usize = 2;
const _: () = assert!(TURNS < 1 << BITS);
const EACH: usize = 64 / BITS;
/// A note has so many bytes at most, some 80,000 pieces that lie apart. What came last isn't in it then. A login takes some 100 KiB of a file
/// of 8 GiB, and 130 of one of 64.
const MOST: usize = 1 << 18;
/// The page that it is noted for, but for what the run's units were made by.
const PAGE: u64 = 0x7761_6e74_2072_756e;

/// What a run begins with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Begins {
    /// A machine that is switched on, or a program.
    Anew,
    /// A machine that goes on from its state. Its code cache is as empty, but nobody boots.
    FromAState,
}

/// The page of the notes of runs that begin like this, with units of this identity.
pub(super) fn page(identity: &[u8], begins: Begins) -> PageDigest {
    PageDigest(super::sums::sum(PAGE + begins as u64, identity))
}

/// The turn in which each of many pieces was wanted first.
struct Turns(Vec<AtomicU64>);

impl Turns {
    fn new(count: usize) -> Turns {
        let words = count.div_ceil(EACH);
        Turns((0..words).map(|_| AtomicU64::new(0)).collect())
    }

    fn of(&self, piece: usize) -> u64 {
        let word = self.0.get(piece / EACH);
        word.map_or(0, |word| {
            word.load(Relaxed) >> (piece % EACH * BITS) & ((1 << BITS) - 1)
        })
    }

    /// The runs of pieces of a turn, with those between them if they are fewer than `near`.
    fn runs(&self, turn: u64, near: usize) -> Vec<Range<usize>> {
        let mut runs: Vec<Range<usize>> = Vec::new();
        let words = self.0.iter().enumerate();
        let some = words.filter(|(_, word)| word.load(Relaxed) != 0);
        let pieces = some.flat_map(|(at, _)| at * EACH..(at + 1) * EACH);
        for piece in pieces.filter(|&piece| self.of(piece) == turn) {
            match runs.last_mut() {
                Some(last) if piece < last.end + near => last.end = piece + 1,
                _ => runs.push(piece..piece + 1),
            }
        }
        runs
    }
}

pub(super) struct Wanted {
    /// By blocks of the table.
    table: Turns,
    /// By pieces of the file.
    units: Turns,
    /// The bytes wanted so far, each once.
    bytes: AtomicU64,
    /// Nobody notes any more.
    is_over: AtomicBool,
    /// When a vCPU rested first, and 1.
    since: AtomicU64,
}

impl Wanted {
    /// For a file of so many bytes with so many blocks of the table at most.
    pub(super) fn new(size: usize, blocks: u64) -> Wanted {
        Wanted {
            table: Turns::new(blocks as usize),
            units: Turns::new(size.div_ceil(PIECE)),
            bytes: AtomicU64::new(0),
            is_over: AtomicBool::new(false),
            since: AtomicU64::new(0),
        }
    }

    pub(super) fn add(&self, range: Range<usize>) {
        if !range.is_empty() {
            for piece in range.start / PIECE..=(range.end - 1) / PIECE {
                self.note_one(&self.units, piece, PIECE);
            }
        }
    }

    /// The same for a block of the table.
    pub(super) fn add_block(&self, slot: u64) {
        self.note_one(&self.table, slot as usize, ALIGN);
    }

    fn note_one(&self, of: &Turns, piece: usize, len: usize) {
        // Most are there.
        if self.is_over.load(Relaxed) || of.of(piece) != 0 {
            return;
        }
        let before = self.bytes.fetch_add(len as u64, Relaxed);
        let turn = if before < FIRST { 1 } else { TURNS };
        if let Some(word) = of.0.get(piece / EACH) {
            let at = piece % EACH * BITS;
            // Another vCPU may have come first.
            let _ = word.try_update(Relaxed, Relaxed, |word| {
                (word >> at & ((1 << BITS) - 1) == 0).then_some(word | turn << at)
            });
        }
    }

    /// Whether the first `age` is over, and nobody has been told so before.
    pub(super) fn is_done(&self, now: u64, age: u64) -> bool {
        if self.is_over.load(Relaxed) {
            return false;
        }
        let since = self.since.compare_exchange(0, now + 1, Relaxed, Relaxed);
        let since = since.unwrap_or_else(|since| since);
        since != 0 && now + 1 - since.min(now + 1) >= age && !self.is_over.swap(true, Relaxed)
    }

    /// What is noted. `place`: where the run's own batches begin. `wide`: so many blocks of the table are in use. `None`: it wanted nothing.
    pub(super) fn note(&self, place: u64, wide: u64) -> Option<Profile> {
        let mut bytes = Vec::from(place.to_le_bytes());
        bytes.extend(wide.to_le_bytes());
        let mut has_some = false;
        'all: for turn in 1..=TURNS {
            for (of, near) in [(&self.table, NEAR), (&self.units, 1)] {
                let mut last = 0;
                for run in of.runs(turn, near) {
                    // Two numbers of 5 bytes at most, and the ends of what is left.
                    if bytes.len() + 10 + 2 * TURNS as usize > MOST {
                        break 'all;
                    }
                    // 0 is the end of a list.
                    varint(&mut bytes, (run.start - last) as u32 + 1);
                    varint(&mut bytes, run.len() as u32);
                    (last, has_some) = (run.end, true);
                }
                bytes.push(0);
            }
        }
        has_some.then(|| Profile::new(&bytes))
    }
}

/// What a note says.
#[derive(Default)]
pub(super) struct Told {
    /// The bytes of the file, in the order to read them.
    pub(super) ranges: Vec<Range<usize>>,
    /// Where the batches of the run begin that has written it.
    pub(super) place: u64,
}

/// `block`: where a block of the table lies in the file. `wide`: so many are in use now, which are some times as many as when it was written.
/// The pages of a block are in it still, or in one of those that got some of them.
pub(super) fn read(
    note: &Profile,
    size: usize,
    wide: u64,
    block: impl Fn(u64) -> usize,
) -> Result<Told, Short> {
    let mut read = Reader(note.bytes());
    let place = u64::from_le_bytes(read.array()?);
    let before = u64::from_le_bytes(read.array()?);
    let mut ranges = Vec::new();
    // One that is as long as it may be ends anywhere.
    while let Ok(blocks) = list(&mut read) {
        for run in blocks {
            for more in (0..wide).step_by(before.max(1) as usize) {
                let (start, end) = (run.start as u64 + more, run.end as u64 + more);
                if start < end.min(wide) {
                    ranges.push(block(start)..block(end.min(wide) - 1) + ALIGN);
                }
            }
        }
        let pieces = list(&mut read).unwrap_or_default();
        let bytes = pieces
            .into_iter()
            .map(|run| run.start * PIECE..size.min(run.end * PIECE));
        ranges.extend(bytes.filter(|range| range.start < range.end));
    }
    Ok(Told { ranges, place })
}

/// The runs of a list, or of what there is of it. `Err`: nothing.
fn list(read: &mut Reader<'_>) -> Result<Vec<Range<usize>>, Short> {
    let mut gap = read.varint()?;
    let (mut runs, mut last) = (Vec::new(), 0);
    while gap != 0 {
        let start = last + gap as usize - 1;
        let Ok(len) = read.varint() else { break };
        last = start + len as usize;
        runs.push(start..last);
        gap = read.varint().unwrap_or(0);
    }
    Ok(runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: usize = 320_000 * PIECE - ALIGN;
    const TABLE: u64 = 1 << 12;
    /// Where the table is here.
    const AT: usize = 100 * ALIGN;

    fn told(wanted: &Wanted, wide: u64) -> Vec<Range<usize>> {
        let note = wanted.note(77, TABLE / 4).unwrap();
        let told = read(&note, SIZE, wide, |slot| AT + slot as usize * ALIGN).unwrap();
        assert_eq!(told.place, 77);
        told.ranges
    }

    fn pieces(of: Range<usize>) -> Range<usize> {
        of.start * PIECE..of.end * PIECE
    }

    fn blocks(of: Range<usize>) -> Range<usize> {
        AT + of.start * ALIGN..AT + of.end * ALIGN
    }

    #[test]
    fn what_was_wanted_is_told_and_nothing_else() {
        let wanted = Wanted::new(SIZE, TABLE);
        assert!(wanted.note(77, 1).is_none());
        for at in [3 * PIECE + 5, 9 * PIECE, 4 * PIECE - 1, SIZE - 1] {
            wanted.add(at..at + 1);
        }
        wanted.add(20 * PIECE - 1..21 * PIECE + 1);
        wanted.add(5..5);
        // Those near each other are read in one piece.
        for slot in [7, 9, 13, 500] {
            wanted.add_block(slot);
        }
        let its = [
            blocks(7..14),
            blocks(500..501),
            pieces(3..4),
            pieces(9..10),
            pieces(19..22),
            319_999 * PIECE..SIZE,
        ];
        assert_eq!(told(&wanted, TABLE / 4), its);
    }

    #[test]
    fn what_was_wanted_first_is_read_first() {
        let wanted = Wanted::new(SIZE, TABLE);
        let first = (FIRST as usize) / PIECE;
        // From the end of the file on, some of it twice.
        for piece in (0..3 * first).rev() {
            wanted.add(piece * PIECE..(piece + 1) * PIECE);
            wanted.add(3 * first * PIECE - 1..3 * first * PIECE);
        }
        let ends = [3, 2, 0];
        let its = ends.windows(2).map(|two| two[1] * first..two[0] * first);
        assert_eq!(told(&wanted, 1), its.map(pieces).collect::<Vec<_>>());
    }

    #[test]
    fn the_blocks_that_got_some_of_a_blocks_pages_since_are_read_as_well() {
        let wanted = Wanted::new(SIZE, TABLE);
        wanted.add_block(5);
        let quarter = (TABLE / 4) as usize;
        let its = [5, quarter + 5, 2 * quarter + 5, 3 * quarter + 5];
        let its = its.map(|slot| blocks(slot..slot + 1));
        assert_eq!(told(&wanted, TABLE), its);
        assert_eq!(told(&wanted, TABLE / 2), its[..2]);
    }

    #[test]
    fn a_note_that_is_full_tells_what_came_first() {
        let wanted = Wanted::new(SIZE, TABLE);
        let all = 0..SIZE / PIECE / 2;
        for piece in all.clone() {
            wanted.add(2 * piece * PIECE..2 * piece * PIECE + 1);
        }
        let note = wanted.note(77, 1).unwrap();
        assert!((MOST - 100..=MOST).contains(&note.bytes().len()));
        // Two bytes for each here.
        let its: Vec<_> = all.map(|piece| pieces(2 * piece..2 * piece + 1)).collect();
        let told = told(&wanted, 1);
        assert!(
            told.len() > 120_000 && told.len() < its.len(),
            "{}",
            told.len()
        );
        assert_eq!(told, its[..told.len()]);
    }

    #[test]
    fn it_ends_once_and_what_is_wanted_later_is_not_noted() {
        let wanted = Wanted::new(SIZE, TABLE);
        wanted.add(0..1);
        assert!(!wanted.is_done(1000, 50) && !wanted.is_done(1049, 50));
        assert!(wanted.is_done(1050, 50));
        assert!(!wanted.is_done(2000, 50));
        wanted.add(7 * PIECE..8 * PIECE);
        wanted.add_block(3);
        assert_eq!(told(&wanted, 1), [pieces(0..1)]);
    }
}
