//! What the translator is told of a page beside its words.

use crate::Words;

/// Guest memory at so many bytes from the first of the words that are translated. What it gives is a hint: a unit is right
/// whatever memory holds, then or later.
pub trait Peek {
    /// False: it can't be read.
    fn read(&mut self, at: i64, to: &mut [u8]) -> bool;

    /// Where the pointer there leads, from the first word on too. `None`: it can't be read, or whoever peeks is not to
    /// know. [`AWAY`]: to what will lie elsewhere in the next start.
    fn pointer(&mut self, at: i64) -> Option<i64> {
        let _ = at;
        None
    }
}

/// Where no branch goes: a unit that knew the way would be wrong in the next start, and is made without.
pub const AWAY: i64 = i64::MAX;

impl<F: FnMut(i64, &mut [u8]) -> bool> Peek for F {
    fn read(&mut self, at: i64, to: &mut [u8]) -> bool {
        self(at, to)
    }
}

/// Nothing can be read.
#[derive(Clone, Copy, Debug)]
pub struct NoPeek;

impl Peek for NoPeek {
    fn read(&mut self, _: i64, _: &mut [u8]) -> bool {
        false
    }
}

/// What is known of a page beside its words. A unit is right whatever it says, and may be better for it.
#[derive(Clone, Copy, Debug)]
pub struct Hints<'a> {
    /// The words, in order, that have met addresses with a tag, which x86 has no pages for. In a context with
    /// [`Ctx::TBI`](crate::Ctx::TBI) the unit is to take the tag out itself there, or the runtime does the instruction each time.
    /// So is what has often met a zero by zero or by infinity that x86 has another answer to, in any context.
    pub tagged: &'a [u16],
    /// Where units of the page are entered already. This one ends in front of these and leaves what follows to them, in the
    /// middle of a loop too: the unit that is entered there has all of the loop, if nobody was before it.
    pub ends: &'a Words,
    /// Where a debugger has a breakpoint for a program: the unit ends in front of these as well, whoever is entered there,
    /// and a branch to its own first word leaves it if that is one of them.
    pub splits: &'a Words,
    /// Which ways the page's conditional branches have been seen to take, a bit for each: on to the next word, and to where
    /// they lead. Code on ways that were never seen, though the other one was, stands behind the rest. `None`: that is not known.
    pub ways: Option<[&'a Words; 2]>,
}

impl Hints<'_> {
    pub const NONE: Hints<'static> = Hints {
        tagged: &[],
        ends: &Words::NONE,
        splits: &Words::NONE,
        ways: None,
    };
}
