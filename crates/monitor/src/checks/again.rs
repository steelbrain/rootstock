//! Units that are [made a second time](make), as they are made and later, and compared.
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use runtime::{Hints, Host, Peek, Reach, Translate, Undone};
use state::{Cpu, Vcpu};
use unit::{Ctx, Unit};

use super::LINES;
use crate::host;
use crate::log::log;
pub(crate) use crate::parts::{Came, make, own};
use crate::parts::{forget, forget_own, note, note_own};
use crate::store;

/// How often a unit was not made again as there was no memory for it, on all vCPUs.
static WITHOUT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn went_without() {
    WITHOUT.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn without() -> u64 {
    WITHOUT.load(Ordering::Relaxed)
}

/// A translator whose units are made twice, and compared.
pub(crate) struct Twice<'a, T>(pub(crate) &'a mut T);

/// What a translator has read of memory.
enum Peeked {
    Bytes(i64, bool, Vec<u8>),
    Pointer(i64, Option<i64>),
}

/// Writes down what memory answers.
struct Notes<'a> {
    peek: &'a mut dyn Peek,
    all: Vec<Peeked>,
}

impl Notes<'_> {
    fn of(peek: &mut dyn Peek) -> Notes<'_> {
        Notes {
            peek,
            all: Vec::new(),
        }
    }
}

impl Peek for Notes<'_> {
    fn read(&mut self, at: i64, to: &mut [u8]) -> bool {
        let read = self.peek.read(at, to);
        self.all.push(Peeked::Bytes(at, read, to.to_vec()));
        read
    }

    fn pointer(&mut self, at: i64) -> Option<i64> {
        let pointer = self.peek.pointer(at);
        self.all.push(Peeked::Pointer(at, pointer));
        pointer
    }
}

/// Answers the same again.
struct Again(vec::IntoIter<Peeked>);

impl Peek for Again {
    fn read(&mut self, at: i64, to: &mut [u8]) -> bool {
        match self.0.next() {
            Some(Peeked::Bytes(its, read, bytes)) if its == at && bytes.len() == to.len() => {
                to.copy_from_slice(&bytes);
                read
            }
            _ => false,
        }
    }

    fn pointer(&mut self, at: i64) -> Option<i64> {
        match self.0.next() {
            Some(Peeked::Pointer(its, pointer)) if its == at => pointer,
            _ => None,
        }
    }
}

/// Units that came out otherwise the second time.
static OTHERWISE: AtomicU64 = AtomicU64::new(0);

impl<T: Translate> Translate for Twice<'_, T> {
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        ctx: Ctx,
        hints: &Hints<'_>,
        peek: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool {
        // A page with a unit at each word has long lists.
        let has_lists = store::has_room_to_spare();
        if !has_lists {
            forget();
        }
        if !super::has_room() {
            forget_own();
            went_without();
            return self.0.translate(words, entry, ctx, hints, peek, out);
        }
        let mut notes = Notes::of(peek);
        if !self.0.translate(words, entry, ctx, hints, &mut notes, out) {
            return false;
        }
        note_own(words, out);
        if has_lists {
            note(words, ctx, entry, hints);
        }
        let mut again = Again(notes.all.into_iter());
        let mut unit = Unit::default();
        host::translator().translate(words, entry, ctx, hints, &mut again, &mut unit);
        if unit != *out && OTHERWISE.fetch_add(1, Ordering::Relaxed) < LINES {
            let at = out.code.iter().zip(&unit.code).position(|(a, b)| a != b);
            log!(
                "checks: WRONG: the unit of word {entry} for {ctx:x?} is another the second time, from byte {at:?} on"
            );
        }
        true
    }

    fn goes_on(&self, word: u32, ctx: Ctx) -> bool {
        self.0.goes_on(word, ctx)
    }

    fn learns(&self, word: u32) -> bool {
        self.0.learns(word)
    }

    fn operate(&mut self, number: u16, cpu: &mut Cpu, word: u32) {
        self.0.operate(number, cpu, word);
    }

    fn access(
        &mut self,
        number: u16,
        vcpu: &mut Vcpu,
        word: u32,
        host: &mut dyn Host,
    ) -> Result<(), Undone> {
        self.0.access(number, vcpu, word, host)
    }

    fn reach(&mut self, vcpu: &Vcpu, word: u32) -> Option<Reach> {
        self.0.reach(vcpu, word)
    }
}
