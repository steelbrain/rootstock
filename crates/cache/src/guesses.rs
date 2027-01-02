//! Where a branch to an address in a register goes, remembered at the branch: at a [`unit::Reloc::Site`].
//!
//! x86's jumps to an address in a register don't go by the CPU's prediction where it must not trust it. In ring 0 of a guest on an AMD
//! Zen 4 each of them waits for its address, some 25 cycles, wherever it went before. A comparison and a direct jump do go by
//! it. So the cache puts [`Guesses`] between such a branch and the lookup: to an address that it went to twice within three turns it
//! goes straight, by an exit like any other. Another drop or link of that code changes that exit alone.
//!
//! A branch asks at its first few turns, and until it has all the guesses that it may have. From then on it goes to the lookup by itself
//! if no guess is right. So one that is seldom taken costs a few questions, and one that always goes elsewhere a few comparisons.
//!
//! **Whoever holds the lock** writes a guess where nobody runs, and lets the branch lead there by one store, as for a link. No guess is
//! taken back before its unit goes.

use alloc::vec::Vec;

use unit::{Ctx, Stub};

use crate::chunks::Chunks;
use crate::links::displacement_of;
use crate::x86::{
    EXIT_CALL, EXIT_LEN, EXIT_LINK, EXIT_WORD, Guesses, NO_LINK, displacement, exit_stub,
};
use crate::{Addresses, Cache, ExitId, Inner, NONE, level};

/// A branch of a placed unit that asked where it is to go: the address behind the call of its stub. Good as long as an [`ExitId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SiteId(pub u64);

/// So many blocks may a site have.
const BLOCKS: usize = 2;
const MOST: u32 = BLOCKS as u32 * Guesses::EACH;
/// After so many questions a site gets no more guesses.
const TURNS: u8 = 12;

/// What is known of a site that asked. Of one that is free only `next` counts.
struct Site {
    next: u32,
    /// Where it went the last two times that it asked. Odd: nowhere.
    last: [u64; 2],
    turns: u8,
    count: u8,
    blocks: [u32; BLOCKS],
}

impl Site {
    const NEW: Site = Site {
        next: NONE,
        last: [1; 2],
        turns: 0,
        count: 0,
        blocks: [NONE; BLOCKS],
    };

    /// The block of each guess, and which it is there.
    fn guesses(&self) -> impl Iterator<Item = (u32, u32)> + use<> {
        let blocks = self.blocks;
        let one = move |n: u32| (blocks[(n / Guesses::EACH) as usize], n % Guesses::EACH);
        (0..u32::from(self.count)).map(one)
    }

    /// Whether it asks no more.
    fn has_ended(&self) -> bool {
        self.turns == TURNS || u32::from(self.count) == MOST
    }

    fn blocks(&self) -> impl Iterator<Item = u32> + use<> {
        self.blocks.into_iter().filter(|&block| block != NONE)
    }
}

/// Those that asked. The number of each is in the data of its stub.
pub(crate) struct Sites {
    all: Chunks<Site>,
    /// The first of those that are free, or [`NONE`].
    free: u32,
    /// [`Tally::guesses`](crate::Tally::guesses).
    pub(crate) told: [u64; 6],
}

impl Sites {
    pub(crate) const fn new() -> Sites {
        Sites {
            all: Chunks::new(),
            free: NONE,
            told: [0; 6],
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        self.all.bytes()
    }

    /// How many are free.
    #[cfg(all(test, not(feature = "orders")))]
    pub(crate) fn free(&self) -> usize {
        let some = |id: u32| (id != NONE).then_some(id);
        core::iter::successors(some(self.free), |&id| some(self.all[id].next)).count()
    }

    /// How many there are, with those.
    #[cfg(all(test, not(feature = "orders")))]
    pub(crate) fn len(&self) -> usize {
        self.all.len()
    }

    fn add(&mut self) -> u32 {
        let index = self.free;
        if index == NONE {
            return self.all.push(Site::NEW);
        }
        self.free = core::mem::replace(&mut self.all[index], Site::NEW).next;
        index
    }
}

impl Cache {
    /// The exit for the address `pc`, which a branch at this site goes to: that of a guess which the site has, or has now. `None`:
    /// it goes there by a lookup.
    ///
    /// The vCPU has just left a unit by this site, and has not been [`Cache::quiet`] or away since.
    #[must_use]
    pub fn guess(&self, site: SiteId, pc: u64, addresses: &dyn Addresses) -> Option<ExitId> {
        let (level, at) = self.place_of(ExitId(site.0))?;
        let exit = self.lock_for(site.0)?.guess(level, at, pc, addresses)?;
        Some(ExitId(self.codes[level].run(exit)))
    }
}

impl Inner {
    fn guess(&mut self, level: usize, at: u32, pc: u64, addresses: &dyn Addresses) -> Option<u32> {
        let (slot, unit) = self.placed.whose_exit(level, at)?;
        let (key, start) = (unit.key(), unit.at);
        if !self.placed[slot].is_live() || !self.sites_of(slot).any(|site| site == at) {
            return None;
        }
        let area = &mut self.code[level].area;
        let mut id = area.load(at + EXIT_LINK);
        if id == NO_LINK {
            id = self.sites.add();
            // Only who has the lock reads that.
            area.copy(at + EXIT_LINK, &id.to_le_bytes());
        }
        let site = &self.sites.all[id];
        let (last, turns, had) = (site.last, site.turns, site.count);
        for (block, n) in site.guesses() {
            let compared =
                [0, 4].map(|half| self.code[level].area.load(block + Guesses::pc(n) + half));
            if u64::from(compared[0]) | u64::from(compared[1]) << 32 == pc {
                return Some(block + Guesses::stub(n) + EXIT_CALL);
            }
        }
        if site.has_ended() {
            return None;
        }
        let word = pc.wrapping_sub(key.va_page).cast_signed() / 4;
        let word = i32::try_from(word).ok().filter(|_| pc.is_multiple_of(4));
        let made = word.filter(|_| last.contains(&pc)).and_then(|word| {
            let link = addresses.stub(Stub::Link, key.ctx)?;
            self.make_guess((level, at, id), slot, (pc, word), link)
        });
        let site = &mut self.sites.all[id];
        site.turns += 1;
        site.last = match made {
            Some(_) => last.map(|last| if last == pc { 1 } else { last }),
            None => [pc, last[0]],
        };
        if site.has_ended() {
            let end = self.end_of(level, at, id);
            let area = &mut self.code[level].area;
            let lookup = start + area.load(at + EXIT_WORD);
            area.store(end, lookup.wrapping_sub(end + 4));
        }
        let has = usize::from(had) + 1;
        let what = [
            (turns == 0, 0),
            (made.is_some(), has),
            (turns + 1 == TURNS && made.is_none(), 1 + MOST as usize),
        ];
        for (is, what) in what {
            self.sites.told[what] += u64::from(is);
        }
        made
    }

    /// The displacement of a site for an address that no guess is.
    fn end_of(&self, level: usize, at: u32, id: u32) -> u32 {
        match self.sites.all[id].guesses().last() {
            Some((block, n)) => block + Guesses::other(n),
            None => displacement_of(&self.code[level].area, at),
        }
    }

    /// Returns the exit. `None`: there is no room, or `link` is out of reach.
    fn make_guess(
        &mut self,
        (level, at, id): (usize, u32, u32),
        slot: u32,
        (pc, word): (u64, i32),
        link: u64,
    ) -> Option<u32> {
        let end = self.end_of(level, at, id);
        let count = u32::from(self.sites.all[id].count);
        let (index, n) = ((count / Guesses::EACH) as usize, count % Guesses::EACH);
        let block = match self.sites.all[id].blocks[index] {
            NONE => {
                let room = self.code[level].space.take_small(Guesses::LEN)?;
                for at in [0, Guesses::LEN - 4] {
                    displacement(room.run(at), link)?;
                }
                let block = room.keep();
                self.placed.lend(level, block..block + Guesses::LEN, slot);
                self.sites.all[id].blocks[index] = block;
                block
            }
            block => block,
        };
        let area = &mut self.code[level].area;
        area.copy(block + Guesses::at(n), &Guesses::code(pc));
        let (stub, exit) = (block + Guesses::stub(n), block + Guesses::exit(n));
        let code = exit_stub(area.run(stub), stub + EXIT_CALL - exit, word, link);
        area.copy(stub, &code);
        // Another address asks again, until the site has all its guesses.
        for (from, to) in [(exit, stub), (block + Guesses::other(n), at - EXIT_CALL)] {
            area.store(from, to.wrapping_sub(from + 4));
        }
        self.fresh.wrote();
        // From here on somebody may be there.
        area.store(end, (block + Guesses::at(n)).wrapping_sub(end + 4));
        self.sites.all[id].count += 1;
        Some(stub + EXIT_CALL)
    }

    /// The sites of a unit: where the data of each is.
    fn sites_of(&self, slot: u32) -> impl Iterator<Item = u32> + use<> {
        let unit = self.placed.of(slot);
        let [exits, sites] = self.placed[slot].stubs();
        let first = unit.at + unit.code_len() + exits;
        (first..first + sites)
            .step_by(EXIT_LEN as usize)
            .map(|stub| stub + EXIT_CALL)
    }

    /// Of those that asked, their numbers.
    pub(crate) fn asked(&self, slot: u32) -> impl Iterator<Item = u32> {
        let area = &self.code[level(self.placed.of(slot).ctx)].area;
        let numbers = self.sites_of(slot).map(|at| area.load(at + EXIT_LINK));
        numbers.filter(|&id| id != NO_LINK)
    }

    /// The exits of a unit's guesses. It allocates only if there are some.
    pub(crate) fn guessed_exits(&self, slot: u32) -> alloc::vec::IntoIter<u32> {
        let guesses = self.asked(slot).flat_map(|id| self.sites.all[id].guesses());
        let exits = guesses.map(|(block, n)| block + Guesses::stub(n) + EXIT_CALL);
        exits.collect::<Vec<u32>>().into_iter()
    }

    /// The guesses of a unit as they lie in memory, in the order of [`Inner::guessed_exits`]: the displacement of each exit, and the
    /// address that is compared. `Err`: a branch or a guess leads here, which is neither its next guess nor its end.
    #[cfg(feature = "checks")]
    pub(crate) fn guesses_in_memory(&self, slot: u32) -> Result<Vec<(u32, u64)>, u64> {
        let unit = self.placed.of(slot);
        let area = &self.code[level(unit.ctx)].area;
        let mut found = Vec::new();
        for (at, (place, lookup)) in self.sites_of(slot).zip(unit.image.view().sites()) {
            let mut from = unit.at + place;
            let goes = |from: u32, to: u32| {
                let is = area.load(from).wrapping_add(from + 4);
                (is == to).then_some(()).ok_or(area.run(is))
            };
            let id = area.load(at + EXIT_LINK);
            let site = (id != NO_LINK).then(|| &self.sites.all[id]);
            for (block, n) in site.into_iter().flat_map(Site::guesses) {
                let guess = block + Guesses::at(n);
                goes(from, guess)?;
                let pc = [0, 4].map(|half| area.load(block + Guesses::pc(n) + half));
                let pc = u64::from(pc[0]) | u64::from(pc[1]) << 32;
                let was = Guesses::code(pc);
                let is = area.bytes(guess, was.len());
                let [other, exit] = [Guesses::other(n), Guesses::exit(n)].map(|at| block + at);
                let same = |from: u32, to: u32| {
                    let range = (from - guess) as usize..(to - guess) as usize;
                    is[range.clone()] == was[range]
                };
                if !(same(guess, other) && same(other + 4, exit)) {
                    return Err(area.run(guess));
                }
                found.push((exit, pc));
                from = other;
            }
            let has_ended = site.is_some_and(Site::has_ended);
            goes(
                from,
                if has_ended {
                    unit.at + lookup
                } else {
                    at - EXIT_CALL
                },
            )?;
        }
        Ok(found)
    }

    /// The bytes of a unit's guesses.
    pub(crate) fn guess_bytes(&self, slot: u32) -> u32 {
        self.guess_blocks(slot).count() as u32 * Guesses::LEN
    }

    /// Where they are.
    pub(crate) fn guess_blocks(&self, slot: u32) -> impl Iterator<Item = u32> {
        self.asked(slot).flat_map(|id| self.sites.all[id].blocks())
    }

    /// Lets the guesses of a unit be right for its page's new address, where nobody is in it.
    pub(crate) fn move_guesses(&mut self, ctx: Ctx, slot: u32, further: u64) {
        let asked: Vec<u32> = self.asked(slot).collect();
        for id in asked {
            let site = &mut self.sites.all[id];
            site.last = [1; 2];
            for (block, n) in site.guesses() {
                // Its exit is counted from the page as well.
                let area = &mut self.code[level(ctx)].area;
                area.add(block + Guesses::pc(n), further);
            }
        }
    }

    /// The blocks of a unit's guesses.
    #[cfg(all(test, not(feature = "orders")))]
    pub(crate) fn blocks_of_sites(&self, slot: u32) -> Vec<u32> {
        let sites = self.asked(slot).map(|id| &self.sites.all[id]);
        sites.flat_map(Site::blocks).collect()
    }

    /// Frees what is known of a unit's sites, and their guesses, once nobody is in it any more. Returns the bytes of code that came
    /// free.
    pub(crate) fn free_sites_of(&mut self, slot: u32) -> u32 {
        let level = level(self.placed.of(slot).ctx);
        let mut bytes = 0;
        let asked: Vec<u32> = self.asked(slot).collect();
        for id in asked {
            let site = &mut self.sites.all[id];
            site.next = core::mem::replace(&mut self.sites.free, id);
            for block in site.blocks() {
                self.code[level].space.give(block, Guesses::LEN);
                bytes += Guesses::LEN;
            }
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use unit::{CALL, JMP, Reloc, Unit};

    use super::*;
    #[cfg(feature = "checks")]
    use crate::Flaw;
    use crate::tests::{A, B, Bench, EVERYWHERE, bench, image, jump, key, only, piece, read};
    use crate::{Found, Gates, Key};

    /// The stub of a site is elsewhere than the others.
    impl Addresses for Bench {
        fn gates(&self, ctx: Ctx) -> Option<Gates> {
            self.at.gates(ctx)
        }
        fn stub(&self, stub: Stub, _: Ctx) -> Option<u64> {
            Some(self.at.0 + if stub == Stub::Site { 1 } else { 0 })
        }
        fn known(&self, id: u32, ctx: Ctx) -> Option<u64> {
            self.at.known(id, ctx)
        }
    }

    fn place(b: &Bench, unit: &Unit) -> Found {
        let (key, now) = (key(1, A), b.cache.now());
        b.cache.place(key, now, None, &image(unit), b).unwrap();
        b.find(&key, 0).unwrap()
    }

    /// Of words 0 and 1: what a branch to an address in a register is, with its lookup at byte 8.
    fn branch() -> Unit {
        Unit {
            code: vec![0x90, 0x90, 0x90, JMP, 0, 0, 0, 0, 0xcc],
            relocs: vec![Reloc::Site { at: 4 }],
            exits: vec![],
            ..piece(0, 0)
        }
    }

    enum Goes {
        /// It asks, here.
        Asks(SiteId),
        /// A guess of it asks for its link.
        Links(ExitId),
        /// To its lookup.
        Looks,
        To(u64),
    }

    /// Where the branch of a unit goes with this address, by its code, and how many comparisons it comes to.
    fn goes(b: &Bench, from: Found, pc: u64) -> (Goes, u32) {
        let (mut at, mut compared) = (jump(from.host + 3), 0);
        loop {
            if at == from.host + 8 {
                return (Goes::Looks, compared);
            }
            match read::<2>(at) {
                [CALL, _] => {
                    let behind = at + 5;
                    let distance = i32::from_le_bytes(read(at + 1));
                    let stub = behind.wrapping_add_signed(distance.into()) - b.at.0;
                    let goes = match stub {
                        0 => Goes::Links(ExitId(behind)),
                        _ => Goes::Asks(SiteId(behind)),
                    };
                    return (goes, compared);
                }
                [0x48, 0xb9] => {
                    compared += 1;
                    assert_eq!(read(at + 10), [0x48, 0x39, 0xc1, 0x0f, 0x85]);
                    let other = i32::from_le_bytes(read(at + 15));
                    if u64::from_le_bytes(read(at + 2)) == pc {
                        assert_eq!(read(at + 19), [0x2e; 3]);
                        at = jump(at + 22);
                    } else {
                        at = (at + 19).wrapping_add_signed(other.into());
                    }
                }
                _ => return (Goes::To(at), compared),
            }
        }
    }

    impl Bench {
        /// As the runtime does it: a vCPU takes the branch. True if it asked.
        fn takes(&self, from: Found, to: Found) -> bool {
            match goes(self, from, to.pc).0 {
                Goes::Asks(site) => {
                    if let Some(exit) = self.cache.guess(site, to.pc, self) {
                        assert_eq!(self.follow(exit), Some((to.pc, Some(to))));
                    }
                    true
                }
                Goes::Links(exit) => {
                    assert_eq!(self.follow(exit), Some((to.pc, Some(to))));
                    true
                }
                Goes::Looks => false,
                Goes::To(host) => {
                    assert_eq!(host, to.host);
                    false
                }
            }
        }

        fn code(&self) -> u64 {
            self.cache.tally().code[0]
        }
    }

    fn targets<const N: usize>(b: &Bench) -> [Found; N] {
        core::array::from_fn(|n| {
            let key = key(2 + n as u64, B + n as u64 * 0x10000);
            b.place(key, &piece(0, 0)).unwrap()
        })
    }

    #[cfg(feature = "checks")]
    #[test]
    fn a_flaw_of_a_branch_or_of_its_guesses_is_seen() {
        let b = bench();
        let from = place(&b, &branch());
        let to: [Found; 2] = targets(&b);
        let looks = || b.cache.look_over_all(&b).map(|(_, flaw)| flaw);
        for to in to {
            assert_eq!(looks(), None);
            assert!(b.takes(from, to) && b.takes(from, to));
        }
        assert_eq!(looks(), None);
        let start = b.at.0;
        let guess = jump(from.host + 3);
        let next = (guess + 19).wrapping_add_signed(i32::from_le_bytes(read(guess + 15)).into());
        let seen = |host: u64| {
            let change = |more: u8| {
                let mut inner = b.cache.inner.lock();
                let area = &mut inner.code[0].area;
                let at = (host - start) as u32;
                let byte = area.bytes(at, 1)[0];
                area.copy(at, &[byte.wrapping_add(more)]);
            };
            change(4);
            let flaw = looks();
            change(4_u8.wrapping_neg());
            assert_eq!(looks(), None);
            flaw
        };
        // The branch, the way on from each guess, and what a guess compares with.
        for (host, leads) in [
            (from.host + 4, guess + 4),
            (guess + 15, next + 4),
            (guess + 11, guess),
        ] {
            assert_eq!(seen(host), Some(Flaw::Branch { host: leads }));
        }
        assert!(matches!(seen(next + 15), Some(Flaw::Branch { .. })));
        for host in [guess + 2, guess + 23] {
            assert!(matches!(seen(host), Some(Flaw::Exit { .. })));
        }
    }

    #[test]
    fn a_branch_goes_straight_where_it_went_twice() {
        let b = bench();
        let from = place(&b, &branch());
        let to: [Found; MOST as usize + 1] = targets(&b);
        let [one, two, three, four, five] = to;
        assert!(b.takes(from, one));
        assert!(b.takes(from, one));
        assert!(!b.takes(from, one));
        // Not twice within three turns, and then twice.
        for to in [two, three, four, two, three, two] {
            assert!(b.takes(from, to));
        }
        for to in [three, four, four] {
            assert!(b.takes(from, to));
        }
        let guesses = [one, two, three, four];
        for (n, to) in (1..).zip(guesses) {
            assert!(
                matches!(goes(&b, from, to.pc), (Goes::To(host), at) if (host, at) == (to.host, n))
            );
        }
        // It has all the guesses that it may have, and asks no more.
        assert!(matches!(goes(&b, from, five.pc), (Goes::Looks, MOST)));
        assert_eq!(b.cache.tally().guesses, [1, 1, 1, 1, 1, 0]);
    }

    #[test]
    fn a_branch_that_goes_elsewhere_each_time_soon_asks_no_more() {
        let b = bench();
        let from = place(&b, &branch());
        let to: [Found; 3] = targets(&b);
        let code = b.code();
        for turn in 0..usize::from(TURNS) {
            assert!(b.takes(from, to[turn % 3]), "turn {turn}");
        }
        assert!(matches!(goes(&b, from, to[0].pc), (Goes::Looks, 0)));
        assert_eq!(b.cache.tally().guesses, [1, 0, 0, 0, 0, 1]);
        assert_eq!(b.code(), code);
    }

    #[test]
    fn a_guess_whose_code_goes_asks_again_and_leads_to_the_new_code() {
        let b = bench();
        let from = place(&b, &branch());
        let [one] = targets(&b);
        assert!(b.takes(from, one));
        b.cache.go_in(2);
        assert!(b.takes(from, one));
        assert!(b.cache.fresh.take_in(2), "a guess was written");
        b.change(2);
        assert!(matches!(goes(&b, from, one.pc), (Goes::Links(_), 1)));
        let new = b.place(key(2, B), &piece(0, 0)).unwrap();
        assert_ne!(new.host, one.host);
        assert!(b.takes(from, new));
        assert!(!b.takes(from, new));
    }

    #[test]
    fn the_guesses_of_a_unit_go_with_it() {
        let b = bench();
        let [one, two, three] = targets(&b);
        let before = b.code();
        for _ in 0..3 {
            let from = place(&b, &branch());
            let without = b.code();
            assert!(b.takes(from, one) && b.takes(from, one));
            assert!(b.takes(from, two) && b.takes(from, two));
            assert_eq!(b.code(), without + u64::from(Guesses::LEN));
            assert!(b.takes(from, three) && b.takes(from, three));
            assert_eq!(b.code(), without + 2 * u64::from(Guesses::LEN));
            b.change(1);
            // What was dropped before is freed.
            b.change(9);
        }
        b.cache.reclaim(&mut b.cache.inner.lock());
        assert_eq!(b.code(), before);
        let inner = b.cache.inner.lock();
        assert_eq!((inner.sites.all.len(), inner.unfreed), (1, [0; 2]));
    }

    /// Where a way out was called from is what the program's own stack says, and so what it likes.
    #[test]
    fn what_a_program_makes_up_as_a_way_out_changes_no_code() {
        let b = bench();
        b.cache.quiet(0);
        let [one, two] = targets(&b);
        let from = place(&b, &branch());
        assert!(b.takes(from, one) && b.takes(from, one));
        let (Goes::Asks(site), _) = goes(&b, from, two.pc) else {
            panic!("it doesn't ask");
        };
        // Another program's, whose way out goes where this one has something else.
        let other = key(7, A);
        let others = b.place(other, &piece(0, (B - A) as i64)).unwrap();
        let gone = b
            .place(key(8, 9 * A), &piece(0, B as i64 - 9 * A as i64))
            .unwrap();
        let goes_out = b.asked(gone);
        b.change(8);

        let start = b.cache.codes[0].run(0);
        let len = [from, one, two, others, gone].map(|unit| unit.host - start);
        let len = len.into_iter().max().unwrap() as usize + 0x1000;
        // SAFETY: as for `read`.
        let code = || unsafe { core::slice::from_raw_parts(start as *const u8, len) }.to_vec();
        let real: Vec<u64> = {
            let inner = b.cache.inner.lock();
            let slots = [from, one, two, others].map(|unit| unit.unit.slot);
            let all = slots.into_iter().flat_map(|slot| inner.exits_of(slot));
            all.map(|exit| b.cache.codes[0].run(exit)).collect()
        };
        assert!(real.contains(&b.asked(others).0) && !real.contains(&goes_out.0));
        let before = code();
        for at in (start..start + len as u64).filter(|at| !real.contains(at)) {
            for to in [one, two, others] {
                assert!(!b.cache.link(ExitId(at), to), "{at:#x}");
                if at != site.0 {
                    assert_eq!(b.cache.guess(SiteId(at), to.pc, &b), None, "{at:#x}");
                }
            }
            let _ = b.follow(ExitId(at));
        }
        for at in [
            0,
            start - 1,
            b.cache.codes[0].run(b.cache.codes[0].len()),
            u64::MAX,
        ] {
            assert_eq!(b.follow(ExitId(at)), None);
            assert_eq!(b.cache.guess(SiteId(at), one.pc, &b), None);
            assert!(!b.cache.link(ExitId(at), one));
        }
        assert!(code() == before, "something was written");
        // And one that is there goes where its own record says, and nowhere else.
        for exit in real {
            let pc = b.follow(ExitId(exit)).unwrap().0;
            for to in [one, two].into_iter().filter(|to| to.pc != pc) {
                assert!(!b.cache.link(ExitId(exit), to));
            }
        }
    }

    /// Its vCPU has been sent to ask, and the code changes before it does.
    #[test]
    fn a_unit_that_was_dropped_gets_no_guess() {
        let b = bench();
        b.cache.quiet(0);
        let from = place(&b, &branch());
        let [one] = targets(&b);
        let (Goes::Asks(site), _) = goes(&b, from, one.pc) else {
            panic!("it doesn't ask");
        };
        assert!(b.takes(from, one));
        b.change(1);
        let code = b.code();
        for _ in 0..2 {
            assert_eq!(b.cache.guess(site, one.pc, &b), None);
        }
        assert_eq!(b.code(), code);
        b.cache.quiet(0);
        let mut inner = b.cache.inner.lock();
        while b.cache.reclaim(&mut inner) {}
        assert_eq!(inner.unfreed, [0; 2]);
    }

    /// A program that ends and starts at another address, all of it as far from the first.
    #[test]
    fn a_page_that_moves_has_guesses_as_far_away_as_before() {
        const FURTHER: u64 = 0x100_0000;
        let b = bench();
        b.cache.quiet(0);
        let from = place(&b, &branch());
        let [one] = targets(&b);
        assert!(b.takes(from, one) && b.takes(from, one));
        b.cache.forget(None, only(5), EVERYWHERE);
        b.cache.quiet(0);

        let moved = |at: u64| Key {
            va_page: at + FURTHER,
            ..key(1, A)
        };
        let from = b.find(&moved(A), 0).unwrap();
        assert!(matches!(goes(&b, from, one.pc), (Goes::Asks(_), 1)));
        let there = one.pc + FURTHER;
        assert!(matches!(goes(&b, from, there), (Goes::Links(_), 1)));
        let two = b
            .find(
                &Key {
                    frame: 2,
                    ..moved(B)
                },
                0,
            )
            .unwrap();
        assert_eq!(two.host, one.host);
        assert!(b.takes(from, two));
        assert!(matches!(goes(&b, from, two.pc), (Goes::To(host), 1) if host == two.host));
    }
}
