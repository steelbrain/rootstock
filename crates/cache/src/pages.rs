//! Pages of code without a space (docs/interfaces/page-marks.md, section 12): what was made from one page of ARM code at one address
//! in one context has a record and a number, whoever runs it. The number says where its record and its lock are.
//!
//! Whoever looks for one takes no lock. A number that he found is good until his next `quiet`: it goes to another page only
//! once every vCPU has been quiet since the last one went.

mod index;
mod record;
mod starts;

use core::sync::atomic::{AtomicU32, Ordering};

use index::Index;
pub(crate) use record::Code;
use regret::Bound;
#[cfg(test)]
pub(crate) use starts::REFUSED;
pub(crate) use starts::{Entries, Gate, Start, Starts};
use unit::Ctx;

use crate::chunks::CHUNK;
use crate::lock::{Lock, Waits};
use crate::marks::Numbers;
use crate::orders::{room, step};
use crate::placed::Chunked;
use crate::{Key, PAGE};

/// Says which page of code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Number(pub(crate) u32);

impl Number {
    /// There are as many.
    pub(crate) const MOST: u32 = 1 << 17;
}

pub(crate) struct Pages {
    records: Chunked<Code>,
    /// By the frame that a page is made from, and by the address it is for.
    frames: Index,
    addresses: Index,
    /// Held as well while a page gets a place, so that no two pages have the same.
    numbers: Lock<Numbers>,
    /// All numbers that were ever given are below it.
    end: AtomicU32,
}

/// The number of a page's address or frame, whether ARM has it in pages of 16 KiB or of 4.
const fn of_page(at: u64) -> u64 {
    at / PAGE
}

impl Pages {
    /// For so many bytes of code, and vCPUs that wait for each other so.
    pub(crate) fn new(code: u32, waits: Waits) -> Pages {
        Pages {
            records: Chunked::new(room(Number::MOST as usize), Code::new),
            frames: Index::new(code),
            addresses: Index::new(code),
            numbers: Lock::new(Numbers::new(room(Number::MOST as usize)), waits),
            end: AtomicU32::new(0),
        }
    }

    /// The bytes that it takes, about, which only grow.
    pub(crate) fn bytes(&self) -> usize {
        let records = self.end.load(Ordering::Relaxed) as usize * size_of::<Code>();
        self.frames.bytes() + self.addresses.bytes() + records.next_multiple_of(CHUNK)
    }

    /// The record of a page. `None`: there was never one with that number.
    pub(crate) fn code(&self, number: Number) -> Option<&Code> {
        self.records.get(number.0)
    }

    /// The page at a place, and its `life` then, unless it is about to go.
    pub(crate) fn at_place(&self, place: &Key) -> Option<(Number, u32)> {
        let mut found = None;
        self.frames.each(of_page(place.frame), |number| {
            if let Some((life, its)) = self.code(number).and_then(Code::place)
                && its == *place
            {
                found = Some((number, life));
            }
        });
        found
    }

    /// Whether there may be a page that is made from a frame, at any address. No: there was none, as whoever looks for one would find.
    pub(crate) fn has_frame(&self, frame: u64) -> bool {
        let mut has = false;
        self.frames.each(of_page(frame), |_| has = true);
        has
    }

    /// The page at a place, or a new one without units. `None`: no number is free. The second is whether it is new.
    pub(crate) fn enter(&self, place: &Key) -> Option<(Number, bool)> {
        if let Some((number, _)) = self.at_place(place) {
            return Some((number, false));
        }
        let mut numbers = self.numbers.lock();
        // Somebody else may have been quicker.
        if let Some((number, _)) = self.at_place(place) {
            return Some((number, false));
        }
        let number = Number(numbers.take()?);
        // The lowest goes first, so about as many are in use.
        regret::filled(Bound::Numbered, number.0.into(), Number::MOST.into());
        self.records.make(number.0);
        step();
        self.end.fetch_max(number.0 + 1, Ordering::SeqCst);
        let code = self.code(number)?;
        code.set_place(place);
        // By its frame last, so that whoever finds it there knows that a TLBI finds it by its address.
        self.addresses.add(of_page(place.va_page), number);
        self.frames.add(of_page(place.frame), number);
        code.stand();
        Some((number, true))
    }

    /// A page is good for another place from now on. Nobody is in it, nor in a table or a link that leads to it.
    pub(crate) fn move_to(&self, number: Number, place: &Key) {
        let _numbers = self.numbers.lock();
        let code = self.code(number);
        if let Some((code, before)) = code.and_then(|code| Some((code, code.last_place()?))) {
            code.go();
            self.frames.remove(of_page(before.frame), number);
            self.addresses.remove(of_page(before.va_page), number);
            code.set_place(place);
            self.addresses.add(of_page(place.va_page), number);
            self.frames.add(of_page(place.frame), number);
            code.stand();
        }
    }

    /// The pages of a context that an address is in, with their `life`, unless they are about to go.
    pub(crate) fn with_address(&self, ctx: Ctx, pc: u64, mut each: impl FnMut(&Code, u32, &Key)) {
        self.addresses.each(of_page(pc), |number| {
            let code = self.code(number);
            if let Some((code, (life, its))) = code.and_then(|code| Some((code, code.place()?)))
                && its.ctx == ctx
                && of_page(its.va_page) == of_page(pc)
                && its.va_page <= pc
            {
                each(code, life, &its);
            }
        });
    }

    /// Whether there is a number for another page.
    pub(crate) fn has_left(&self) -> bool {
        self.numbers.lock().has_left()
    }

    /// Has only so many numbers left.
    #[cfg(test)]
    pub(crate) fn leave(&self, count: usize) {
        self.numbers.lock().leave(count);
    }

    /// How many numbers are given.
    #[cfg(all(test, not(feature = "orders")))]
    pub(crate) fn taken(&self) -> usize {
        self.numbers.lock().taken()
    }

    /// Forgets a page and gives its number back. Every vCPU has been quiet since nothing led to it any more, and no set
    /// has a mark for it.
    pub(crate) fn free(&self, number: Number) {
        let mut numbers = self.numbers.lock();
        let code = self.code(number);
        if let Some((code, place)) = code.and_then(|code| Some((code, code.last_place()?))) {
            self.frames.remove(of_page(place.frame), number);
            self.addresses.remove(of_page(place.va_page), number);
            code.clear_place();
            numbers.give(number.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;
    use alloc::vec::Vec;

    use super::*;

    const EL0: Ctx = Ctx(0);

    fn place(frame: u64, va_page: u64, ctx: Ctx) -> Key {
        Key {
            frame,
            va_page,
            ctx,
        }
    }

    fn number_at(pages: &Pages, at: &Key) -> Option<Number> {
        pages.at_place(at).map(|(number, _)| number)
    }

    fn all_at(pages: &Pages, pc: u64) -> Vec<Number> {
        let mut found = Vec::new();
        pages.with_address(EL0, pc, |code, _, _| {
            let its = |&number: &Number| core::ptr::eq(code, pages.code(number).unwrap());
            found.push((0..Number::MOST).map(Number).find(its).unwrap());
        });
        found.sort_unstable();
        found
    }

    #[test]
    fn a_place_has_one_page_whoever_asks_for_it() {
        let pages = Pages::new(1 << 24, Waits::SPINNING);
        let at = place(PAGE, 7 * PAGE, EL0);
        assert_eq!(pages.at_place(&at), None);
        let (one, new) = pages.enter(&at).unwrap();
        assert!(new);
        assert_eq!(pages.enter(&at), Some((one, false)));
        assert_eq!(number_at(&pages, &at), Some(one));
        for other in [
            place(2 * PAGE, 7 * PAGE, EL0),
            place(PAGE, 8 * PAGE, EL0),
            place(PAGE, 7 * PAGE, Ctx::EL1),
            place(PAGE, 7 * PAGE + 4096, EL0),
            // The first 4 KiB of the same, which ARM has as a page of its own now.
            place(crate::frame(PAGE, 1024), 7 * PAGE, EL0),
        ] {
            assert_eq!(pages.at_place(&other), None);
            let (its, new) = pages.enter(&other).unwrap();
            assert!(new && its != one);
        }
        assert_eq!(all_at(&pages, 7 * PAGE).len(), 3);
        assert_eq!(all_at(&pages, 7 * PAGE + 4096).len(), 4, "of either size");
    }

    #[test]
    fn a_page_that_goes_makes_place_for_another_and_keeps_its_number_until_it_is_free() {
        let pages = Pages::new(1 << 24, Waits::SPINNING);
        let at = place(PAGE, 7 * PAGE, EL0);
        let (number, _) = pages.enter(&at).unwrap();
        pages.code(number).unwrap().go();
        assert_eq!(pages.at_place(&at), None, "nobody is to go there");
        assert_eq!(all_at(&pages, 7 * PAGE), []);
        let (next, new) = pages.enter(&at).unwrap();
        assert!(new && next != number);
        pages.free(number);
        assert_eq!(all_at(&pages, 7 * PAGE), [next]);
        let (again, _) = pages.enter(&place(3 * PAGE, 0, EL0)).unwrap();
        assert_eq!(again, number, "the lowest that is free");
        assert_eq!(number_at(&pages, &at), Some(next));
    }

    #[test]
    fn the_indexes_say_what_a_plain_map_says() {
        let pages = Pages::new(1 << 24, Waits::SPINNING);
        let mut plain = BTreeMap::new();
        let mut random = 1u64;
        let mut next = |below: u64| {
            random = random.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (random >> 33) % below
        };
        for round in 0..20_000 {
            let at = place(next(200) * PAGE, next(300) * PAGE, EL0);
            match plain.remove(&(at.va_page, at.frame)) {
                Some(number) if next(2) == 0 => {
                    assert_eq!(number_at(&pages, &at), Some(number));
                    pages.code(number).unwrap().go();
                    pages.free(number);
                }
                Some(number) => {
                    assert_eq!(pages.enter(&at), Some((number, false)));
                    plain.insert((at.va_page, at.frame), number);
                }
                None => {
                    let (number, new) = pages.enter(&at).unwrap();
                    assert!(new && plain.values().all(|&other| other != number));
                    plain.insert((at.va_page, at.frame), number);
                }
            }
            if round % 100 == 0 {
                let at = next(300) * PAGE;
                let range = plain.range((at, 0)..=(at, u64::MAX));
                let mut there: Vec<_> = range.map(|(_, &number)| number).collect();
                there.sort_unstable();
                assert_eq!(all_at(&pages, at + 4), there);
            }
        }
    }
}
