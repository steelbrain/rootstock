//! What was thrown away for want of room, and was needed again: see the README. All vCPUs count together, so what is one vCPU's
//! alone has its number in the hash.
#![no_std]

#[cfg(test)]
mod audit;
pub mod locks;
#[cfg(any(test, feature = "counts"))]
mod memory;

/// Whether anything is counted. For whoever has to go through what goes to say what it was.
pub const ON: bool = cfg!(any(test, feature = "counts"));

macro_rules! bounds {
    ($($(#[$doc:meta])* $bound:ident $name:literal $of:expr,)*) => {
        /// Everything with a bound that throws something away.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Bound { $($(#[$doc])* $bound),* }

        /// The name of each, in the same order.
        pub const NAMES: &[&str] = &[$($name),*];

        /// The constants and shares that say how much each may have, by file and name.
        #[cfg(test)]
        const CONSTANTS: &[&[&str]] = &[$(&$of),*];
    };
}

bounds! {
    /// There were more units at hand than may be.
    AtHand "units at hand" [
        "cache/store/kept.rs at_hand", "cache/store/kept.rs bytes", "cache/store/kept.rs half", "cache/store/kept.rs most", "cache/store/kept.rs most"
    ],
    /// There were more units that this run has added to the file than are noted.
    Added "units that the file got" ["cache/store/table.rs ROWS"],
    /// The rows of a block of the translation file's table. The cost is that of reading it again, without the
    /// waits for a disk that has it later.
    Table "blocks of the file's table at hand" ["cache/store/kept.rs table"],
    /// Where an address leads by the last lookup table that translated code looks at. Another address took its place. The cost is from
    /// where the runtime looks for the code on, without the way out of the code and back.
    Jumps "jumps in the lookup tables" [],
    /// Where an address leads that a vCPU left the code for. The cost is the same.
    Known "code that a way out leads to" ["cache/placed.rs places"],
    /// A large piece of memory whose frames don't lie together, as the heap had no such block. Nothing is lost by that, but the memory is
    /// slower.
    Joined "large pieces of single frames" ["monitor/joined.rs PAGES"],
    /// A jump from one unit to another, of which one went.
    LinkGone "links as a unit went" [],
    /// The same, and the page of one fell asleep or moved.
    LinkAsleep "links as a page fell asleep" [],
    /// The same, and the page of one came to another run.
    LinkRun "links as a page changed its run" [],
    /// There were more profiles of pages at hand than may be.
    Profiles "profiles at hand" ["cache/store/kept.rs profiles"],
    /// The same of the words that a page's units are entered at. The cost is that of reading them all.
    Entries "words that units are entered at" ["cache/store/kept.rs entries"],
    /// A page in a vCPU's x86 tables, whose program's tables went for another program's. The cost is that of the fault that has it
    /// again, from the walk of ARM's tables on.
    Spaces "pages of programs beyond those with tables" ["mmu/shadow.rs SETS"],
    /// The same, and it went as the vCPU had no frames left for tables.
    Frames "pages for want of frames for tables" ["monitor/shares.rs MOST", "monitor/shares.rs frames", "mmu/shadow.rs frames", "mmu/shadow.rs LOW_FRAMES"],
    /// The same, and it went as its program had missed too many `TLBI`s to follow them all.
    Missed "pages of programs that missed too many TLBIs" ["mmu/shadow.rs RECENT", "monitor/tables.rs LOG"],
    /// The walk to a device's page, which another one's took the place of. The cost is that of the next walk there.
    Devices "walks to pages of devices" ["mmu/shadow.rs DEVICES"],
    /// 32 MiB with global pages that got no place. From then on a `TLBI` for one program is for all, so what this costs is with the pages.
    Libraries "places of what programs share" ["mmu/shadow/origins.rs PLACES"],
    /// What a vCPU knows of an instruction that it leaves the code at, for the runtime. The cost is that of finding it out.
    Exits "places that vCPUs leave code at" ["runtime/exits.rs SETS", "runtime/exits.rs WAYS"],
    /// The same, for a fault.
    Faults "places that fault" ["monitor/host.rs KNOWN"],
    /// The same, for an access to a device.
    Reached "places that reach devices" ["monitor/host.rs REACHED"],
    /// Where an exception stopped a vCPU in the middle of a unit. What it costs isn't known: the way back goes by the runtime.
    Stops "places that exceptions stopped at" ["monitor/host.rs STOPS"],
    /// The same, for the runtime. The way back takes a walk and a lookup.
    Places "places that vCPUs come back to" ["runtime/lib.rs PLACES"],
    /// Parts of the kernel's half, or of a program's, that got no place, for want of room or as a program has a block there. A `TLBI` of
    /// all for one vCPU then goes through that whole half. What that costs isn't known.
    Parts "parts of a half" ["mmu/shadow/places.rs MOST", "mmu/shadow/places.rs MOST_OF_A_SET"],
    /// The copy of 4 KiB of a program's table or the kernel's, and the note that they were compared once. What it costs isn't known: the vCPU
    /// compares them entry by entry until it has a copy again.
    Copies "copies of tables that are written" ["mmu/shadow/copies.rs MOST", "mmu/shadow/copies.rs OF_A_SET", "mmu/shadow/copies.rs ONCE"],
    /// The digest of a page whose units went. All go at once. The cost is that of reading the page again.
    Digests "digests of pages that made room" ["cache/lib.rs REMEMBERED", "cache/lib.rs most_notes"],
    /// A page of code has a number. If none is left, the pages used longest ago go.
    Numbered "pages of code with a number" ["cache/pages.rs MOST"],
    /// The same for the runs that pages are in, each of which has a mark.
    Marked "runs of pages with a mark" ["cache/marks.rs MARKS"],
    /// A translation took so long that it isn't known any more whether a drop was for it: it begins again.
    Overtaken "translations that took too long to check" ["cache/moments.rs KEPT"],
    /// The words of a page that need help for a tag in an address, which its units are made without. All go at once. What it costs isn't
    /// known: they are met once more, each with a unit that goes and is made again.
    Tagged "pages with words that met tags" [],
    /// A word that was met once so. The cost isn't known: the runtime helps once more.
    Met "words that met a tag once" ["cache/lib.rs MET"],
}

/// Cycles of the CPU's clock, or 0 if nothing is counted.
#[must_use]
#[inline]
pub fn now() -> u64 {
    #[cfg(all(any(test, feature = "counts"), target_arch = "x86_64"))]
    // SAFETY: every x86-64 CPU has it, and the monitor lets no code turn it off.
    let now = unsafe { core::arch::x86_64::_rdtsc() };
    #[cfg(not(all(any(test, feature = "counts"), target_arch = "x86_64")))]
    let now = 0;
    now
}

/// A hash of some numbers. The order counts.
#[must_use]
#[inline]
pub fn hash(of: &[u64]) -> u64 {
    if !ON {
        return 0;
    }
    of.iter().fold(0, |all, of| {
        let mixed = (all ^ of).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        mixed ^ mixed >> 32
    })
}

#[cfg(any(test, feature = "counts"))]
mod on {
    use super::{Bound, NAMES};
    use crate::memory::{Memory, Told};

    static ALL: [Memory; NAMES.len()] = [const { Memory::NEW }; NAMES.len()];

    /// This went, by its hash, as there was no more room.
    pub fn thrown(bound: Bound, what: u64) {
        ALL[bound as usize].thrown(what);
    }

    /// Somebody makes this now. Whether it went before is in the answer, for what it cost.
    #[must_use]
    pub fn needed(bound: Bound, what: u64) -> Again {
        Again(ALL[bound as usize].needed(what).map(|times| (bound, times)))
    }

    /// `now` of `most` are in use.
    pub fn filled(bound: Bound, now: u64, most: u64) {
        ALL[bound as usize].filled(now, most);
    }

    /// Something that went before, and for how many it stands.
    #[derive(Debug)]
    pub struct Again(Option<(Bound, u64)>);

    impl Again {
        /// It did not go before.
        pub const NONE: Again = Again(None);

        /// Whether it went before.
        #[must_use]
        pub fn is_known(&self) -> bool {
            self.0.is_some()
        }

        /// It is there again. That took from `since` on, by [`now`](super::now).
        pub fn took(self, since: u64) {
            self.cost(super::now().wrapping_sub(since));
        }

        /// It is there again, for so many cycles.
        pub fn cost(self, cycles: u64) {
            if let Some((bound, times)) = self.0 {
                ALL[bound as usize].took(cycles * times);
            }
        }
    }

    /// What came of each, the dearest first.
    pub fn told(mut with: impl FnMut(&'static str, Told)) {
        let mut all =
            core::array::from_fn::<_, { NAMES.len() }, _>(|at| (NAMES[at], ALL[at].told()));
        all.sort_unstable_by_key(|(_, told)| core::cmp::Reverse(told.cost));
        for (name, told) in all {
            with(name, told);
        }
    }

    /// Begins again from nothing. What went is still known.
    pub fn clear() {
        ALL.iter().for_each(Memory::clear);
    }
}

#[cfg(not(any(test, feature = "counts")))]
mod off {
    use super::Bound;

    /// Nothing, as this monitor doesn't count.
    #[inline]
    pub fn thrown(_: Bound, _: u64) {}

    /// Nothing, as this monitor doesn't count.
    #[must_use]
    #[inline]
    pub fn needed(_: Bound, _: u64) -> Again {
        Again
    }

    /// Nothing, as this monitor doesn't count.
    #[inline]
    pub fn filled(_: Bound, _: u64, _: u64) {}

    /// Nothing, as this monitor doesn't count.
    #[derive(Debug)]
    pub struct Again;

    impl Again {
        /// It did not go before.
        pub const NONE: Again = Again;

        /// Never.
        #[must_use]
        #[inline]
        pub fn is_known(&self) -> bool {
            false
        }

        /// Nothing, as this monitor doesn't count.
        #[inline]
        pub fn took(self, _: u64) {}

        /// Nothing, as this monitor doesn't count.
        #[inline]
        pub fn cost(self, _: u64) {}
    }
}

#[cfg(not(any(test, feature = "counts")))]
pub use off::*;
#[cfg(any(test, feature = "counts"))]
pub use {memory::Told, on::*};
