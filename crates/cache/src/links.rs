//! Which exits jump to which units.
//!
//! What is known of an exit is behind its stub, in the code area ([`write_exit`](crate::x86::write_exit)): whoever leaves by it
//! has just read that line. Only a linked one has more, a [`Link`], as fewer than half are.
//!
//! An exit is named by the place of its data in the area of its level.

use alloc::vec::Vec;

use regret::Bound;

use crate::chunks::CHUNK;
use crate::x86::{
    CAME, EXIT_BACK, EXIT_CALL, EXIT_LEN, EXIT_LINK, EXIT_WORD, LINKED, NO_LINK, displacement,
};
use crate::{Area, Found, Inner, Key, NONE, Placed, UnitId, level, slots_of};

/// Of an exit that jumps to another unit, or to its own.
#[derive(Clone, Copy)]
pub(crate) struct Link {
    /// [`NONE`] if this is a hole, of which only `after` counts: the next hole of its [`Part`].
    pub(crate) exit: u32,
    /// The slot of the unit, and [`STRAIGHT`].
    to: u32,
    /// The exits that are linked to one slot are two lists, as thousands may be linked to one function: this one's neighbours in
    /// its list, or [`NONE`].
    pub(crate) before: u32,
    pub(crate) after: u32,
}

/// The exit jumps to the code itself, and not to the gate in front of it.
const STRAIGHT: u32 = 1 << 31;

impl Link {
    /// The slot of the unit.
    pub(crate) fn to(&self) -> u32 {
        self.to & !STRAIGHT
    }

    /// Whether it goes past the gate.
    pub(crate) fn is_straight(&self) -> bool {
        self.to & STRAIGHT != 0
    }

    /// Which of the slot's lists it is in.
    fn list(&self) -> usize {
        usize::from(self.is_straight())
    }
}

/// A piece of memory with links, that comes and goes.
struct Part {
    /// Room for [`Links::EACH`].
    links: Vec<Link>,
    /// The first hole, as its place in `links`, or [`NONE`]. They are lists of their own, so that a part can go with its holes.
    hole: u32,
    holes: u32,
}

/// The links, by numbers. After a time with more of them there are holes, and whoever has the lock [moves](Inner::gather_links) some of
/// the last links there, so that their memory goes back.
pub(crate) struct Links {
    parts: Vec<Part>,
    /// The first part that may have a hole.
    open: usize,
    /// All of them.
    holes: usize,
    /// The last part's links below this have been moved away. There is no part behind it that has.
    moved: u32,
    /// How often one was looked at.
    #[cfg(test)]
    pub(crate) looks: core::cell::Cell<usize>,
}

/// Where [`Inner::straighten`] goes on. Thousands of links may stay as they are, so it doesn't begin at the first of them again.
#[derive(Clone, Copy)]
pub(crate) enum Straightened {
    /// With this link to the gates of a unit, or with those of the next unit if it is [`NONE`].
    To { slot: u32, link: u32 },
    /// Behind so many exits of a unit, and all links to the page.
    From { slot: u32, exits: usize },
}

/// The bytes of a [`Part`]. Small ones in tests, so that they come and go there too.
const PART: usize = if cfg!(any(test, feature = "orders")) {
    1 << 8
} else {
    CHUNK
};

impl Links {
    const EACH: usize = PART / size_of::<Link>();

    pub(crate) const fn new() -> Links {
        Links {
            parts: Vec::new(),
            open: 0,
            holes: 0,
            moved: 0,
            #[cfg(test)]
            looks: core::cell::Cell::new(0),
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        self.parts.len() * PART
    }

    /// How many there are, with the holes.
    pub(crate) fn len(&self) -> usize {
        let last = self.parts.last().map_or(0, |last| last.links.len());
        self.parts.len().saturating_sub(1) * Links::EACH + last
    }

    pub(crate) fn get(&self, link: u32) -> &Link {
        #[cfg(test)]
        self.looks.set(self.looks.get() + 1);
        &self.parts[link as usize / Links::EACH].links[link as usize % Links::EACH]
    }

    fn at(&mut self, link: u32) -> &mut Link {
        &mut self.parts[link as usize / Links::EACH].links[link as usize % Links::EACH]
    }

    /// The number of the first hole in the first of `parts` that has one, which is none any more.
    fn fill(&mut self, parts: usize) -> Option<u32> {
        while self.open < parts {
            let part = &mut self.parts[self.open];
            if part.hole != NONE {
                let hole = part.hole;
                part.hole = part.links[hole as usize].after;
                part.holes -= 1;
                self.holes -= 1;
                return Some((self.open * Links::EACH) as u32 + hole);
            }
            self.open += 1;
        }
        None
    }

    fn add(&mut self, link: Link) -> u32 {
        if let Some(hole) = self.fill(self.parts.len()) {
            *self.at(hole) = link;
            return hole;
        }
        let number = self.len() as u32;
        match self.parts.last_mut() {
            Some(last) if last.links.len() < Links::EACH => last.links.push(link),
            _ => {
                let mut links = Vec::with_capacity(Links::EACH);
                links.push(link);
                self.parts.push(Part {
                    links,
                    hole: NONE,
                    holes: 0,
                });
                self.moved = 0;
            }
        }
        number
    }

    /// Makes a hole of one that is in no list any more.
    fn take(&mut self, link: u32) {
        let (part, inside) = (link as usize / Links::EACH, link % Links::EACH as u32);
        self.open = self.open.min(part);
        let part = &mut self.parts[part];
        part.links[inside as usize] = Link {
            exit: NONE,
            to: 0,
            before: NONE,
            after: core::mem::replace(&mut part.hole, inside),
        };
        part.holes += 1;
        self.holes += 1;
    }

    /// All that there are, with their numbers. Panics if the holes aren't what is said of them.
    #[cfg(all(test, not(feature = "orders")))]
    pub(crate) fn all(&self) -> Vec<(u32, Link)> {
        let (mut all, mut holes) = (Vec::new(), 0);
        for (n, part) in self.parts.iter().enumerate() {
            let its = (0..).zip(&part.links);
            let first = (n * Links::EACH) as u32;
            let there = its.filter(|(_, link)| link.exit != NONE);
            all.extend(there.map(|(inside, link)| (first + inside, *link)));
            let hole = |&at: &u32| Some(part.links[at as usize].after).filter(|&at| at != NONE);
            let listed = core::iter::successors(Some(part.hole).filter(|&at| at != NONE), hole);
            let listed: Vec<_> = listed.take(part.links.len() + 1).collect();
            assert!(
                listed
                    .iter()
                    .all(|&at| part.links[at as usize].exit == NONE),
                "a link is a hole"
            );
            assert_eq!(listed.len(), part.holes as usize, "holes of part {n}");
            assert!(
                n >= self.open || listed.is_empty(),
                "nobody finds a hole of part {n}"
            );
            holes += listed.len();
        }
        assert_eq!(
            (holes, all.len() + holes),
            (self.holes, self.len()),
            "holes"
        );
        all
    }

    /// Whether more than an eighth are holes, and so many are in front of the last part that all of its links have room there.
    fn is_thin(&self) -> bool {
        self.holes > self.len() / 8 + Links::EACH
    }

    /// The next link of the last part that is no hole, after at most so many places, of which it takes those that it looked at. `None` if
    /// there are none in as many. The part goes once it has none at all.
    fn last(&mut self, places: &mut usize) -> Option<u32> {
        let part = self.parts.last()?;
        while *places > 0 && (self.moved as usize) < part.links.len() {
            *places -= 1;
            if part.links[self.moved as usize].exit != NONE {
                return Some(((self.parts.len() - 1) * Links::EACH) as u32 + self.moved);
            }
            self.moved += 1;
        }
        if self.moved as usize == part.links.len() {
            // Since then others may have come to places that were passed.
            self.moved = 0;
            if part.holes as usize == part.links.len() {
                self.holes -= part.links.len();
                self.parts.pop();
            }
        }
        None
    }
}

/// Where the displacement of an exit's jump is in the area.
pub(crate) fn displacement_of(area: &Area, exit: u32) -> u32 {
    exit - area.load(exit + EXIT_BACK)
}

/// The words from the start of its unit's page to where it goes.
pub(crate) fn word_of(area: &Area, exit: u32) -> i32 {
    area.load(exit + EXIT_WORD).cast_signed()
}

impl Inner {
    /// The exits of a unit, those of its [guesses](crate::guesses) included.
    pub(crate) fn exits_of(&self, slot: u32) -> impl Iterator<Item = u32> + use<> {
        self.own_exits(slot).chain(self.guessed_exits(slot))
    }

    /// Those that the translator made, in the order of its list.
    pub(crate) fn own_exits(&self, slot: u32) -> impl Iterator<Item = u32> + Clone + use<> {
        let unit = self.placed.of(slot);
        let first = unit.at + unit.code_len();
        (first..first + self.placed[slot].stubs()[0])
            .step_by(EXIT_LEN as usize)
            .map(|stub| stub + EXIT_CALL)
    }

    /// The slot of an exit's unit, that unit, and the address that the exit goes to. `None` if there is no exit.
    pub(crate) fn exit(&self, level: usize, exit: u32) -> Option<(u32, &Placed, u64)> {
        let (slot, unit) = self.placed.whose_exit(level, exit)?;
        let own = exit.wrapping_sub(unit.at + unit.code_len()) < self.placed[slot].stubs()[0];
        if !own && !self.guessed_exits(slot).any(|guessed| guessed == exit) {
            return None;
        }
        Some((
            slot,
            unit,
            unit.address(word_of(&self.code[level].area, exit)),
        ))
    }

    /// Its link, if it has one.
    pub(crate) fn link_of(&self, level: usize, exit: u32) -> Option<&Link> {
        self.link_at(level, exit).map(|link| self.links.get(link))
    }

    fn link_at(&self, level: usize, exit: u32) -> Option<u32> {
        let link = self.code[level].area.load(exit + EXIT_LINK) & NO_LINK;
        (link != NO_LINK).then_some(link)
    }

    /// Whether a vCPU has come to it. `None`: that is not known.
    pub(crate) fn has_come(&self, level: usize, exit: u32) -> Option<bool> {
        let data = self.code[level].area.load(exit + EXIT_LINK);
        (data & (CAME | LINKED) != LINKED).then_some(data & CAME != 0)
    }

    /// Notes that an exit is linked to a unit now, whether past its gate, and whether as a vCPU came to it.
    pub(crate) fn add_link(
        &mut self,
        level: usize,
        exit: u32,
        to: u32,
        is_straight: bool,
        came: bool,
    ) {
        self.unlink(level, exit);
        let link = self.links.add(Link {
            exit,
            to: if is_straight { to | STRAIGHT } else { to },
            before: NONE,
            after: NONE,
        });
        self.attach(link);
        self.name_link(level, exit, link, if came { CAME } else { LINKED });
    }

    /// Puts a link into its list.
    fn attach(&mut self, link: u32) {
        let (to, list) = (self.links.get(link).to(), self.links.get(link).list());
        let after = core::mem::replace(&mut self.placed[to].lists[list], link);
        let its = self.links.at(link);
        (its.before, its.after) = (NONE, after);
        if after != NONE {
            self.links.at(after).before = link;
        }
    }

    /// Takes a link out of its list.
    fn detach(&mut self, link: u32) {
        let its = self.links.get(link);
        let (to, list, before, after) = (its.to(), its.list(), its.before, its.after);
        if let Some(Straightened::To { link: next, .. }) = &mut self.straightened
            && *next == link
        {
            *next = after;
        }
        if after != NONE {
            self.links.at(after).before = before;
        }
        if before == NONE {
            self.placed[to].lists[list] = after;
        } else {
            self.links.at(before).after = after;
        }
    }

    /// Has a link go to where its unit is entered from now on, `host`: the code itself, or the gate in front of it. False, and nothing
    /// changes, if that is too far.
    pub(crate) fn turn_link(
        &mut self,
        level: usize,
        exit: u32,
        host: u64,
        is_straight: bool,
    ) -> bool {
        let area = &mut self.code[level].area;
        let at = displacement_of(area, exit);
        let Some((distance, link)) =
            displacement(area.run(at), host).zip(self.link_at(level, exit))
        else {
            return false;
        };
        if self.links.get(link).is_straight() != is_straight {
            self.detach(link);
            self.links.at(link).to ^= STRAIGHT;
            self.attach(link);
        }
        self.code[level].area.store(at, distance);
        if !is_straight {
            // From straight to a gate, which nobody may pass by any more. The other way round both are right.
            self.fresh.wrote();
        }
        true
    }

    /// Has a straight link go to the gate, as whoever is where it comes from need not have found where it goes any more. If there can be no
    /// gate it is cut.
    pub(crate) fn bend(&mut self, level: usize, exit: u32) {
        let to = self.link_of(level, exit).map(Link::to);
        let gate = to
            .zip(self.exit(level, exit).map(|(.., pc)| pc))
            .and_then(|(slot, pc)| {
                let key = self.placed.of(slot).key();
                let host = self.host_at(slot, pc)?;
                let generation = self.placed.generation(slot);
                let unit = UnitId { slot, generation };
                self.way_to(&key, Found { unit, pc, host })
            });
        if !gate.is_some_and(|gate| self.turn_link(level, exit, gate, false)) {
            self.ask_again(level, exit, Bound::LinkRun);
        }
    }

    /// Only who has the lock reads that. `who` is added to what is known of who came.
    fn name_link(&mut self, level: usize, exit: u32, link: u32, who: u32) {
        let area = &mut self.code[level].area;
        let data = link | who | area.load(exit + EXIT_LINK) & !NO_LINK;
        area.copy(exit + EXIT_LINK, &data.to_le_bytes());
    }

    /// Forgets where an exit is linked to. The jump itself stays, so whoever calls this writes it anew, or nobody would know of it.
    fn unlink(&mut self, level: usize, exit: u32) {
        let Some(link) = self.link_at(level, exit) else {
            return;
        };
        self.name_link(level, exit, NO_LINK, 0);
        self.detach(link);
        self.links.take(link);
    }

    /// Has some of the last links go to where holes are, if there are many, and looks at so many `places` at most for them. A link has
    /// its number in its exit, in its neighbours and in its unit's slot, and only whoever has the lock reads these.
    pub(crate) fn gather_links(&mut self, mut places: usize) {
        while places > 0 && self.links.is_thin() {
            let Some(from) = self.links.last(&mut places) else {
                continue;
            };
            let Some(to) = self.links.fill(self.links.parts.len() - 1) else {
                return;
            };
            let its = *self.links.at(from);
            *self.links.at(to) = its;
            let slot = its.to();
            if its.before == NONE {
                self.placed[slot].lists[its.list()] = to;
            } else {
                self.links.at(its.before).after = to;
            }
            if its.after != NONE {
                self.links.at(its.after).before = to;
            }
            self.name_link(level(self.placed.of(slot).ctx), its.exit, to, 0);
            if let Some(Straightened::To { link: next, .. }) = &mut self.straightened
                && *next == from
            {
                *next = to;
            }
            self.links.take(from);
        }
    }

    /// Cuts one link: the exit jumps to its stub.
    pub(crate) fn ask_again(&mut self, level: usize, exit: u32, why: Bound) {
        self.turn_back(level, exit, why);
        self.fresh.wrote();
    }

    /// Has a unit that goes lead nowhere: its exits jump to their stubs. A vCPU may still be in it, or have it on its return stack, and get
    /// the mark of a run later. Where the unit led may have left that run by then, and nobody would have turned the jump away from there.
    pub(crate) fn cut_out(&mut self, level: usize, slot: u32) {
        let mut any = false;
        for exit in self.exits_of(slot) {
            // The others ask as it is.
            if self.link_at(level, exit).is_some() {
                self.turn_back(level, exit, Bound::LinkGone);
                any = true;
            }
        }
        if any {
            self.fresh.wrote();
        }
    }

    /// Cuts one link, for whoever says that code [was written](crate::fresh::Fresh::wrote).
    fn turn_back(&mut self, level: usize, exit: u32, why: Bound) {
        self.tell_cut(level, exit, why);
        self.unlink(level, exit);
        let area = &mut self.code[level].area;
        let at = displacement_of(area, exit);
        // Both are in one area, less than 2 GiB long.
        area.store(at, (exit - EXIT_CALL).wrapping_sub(at + 4));
    }

    /// Tells that a link is about to go, if there is one and that is counted.
    fn tell_cut(&self, level: usize, exit: u32, why: Bound) {
        if regret::ON
            && self.link_of(level, exit).is_some()
            && let Some(name) = self.name_of(level, exit)
        {
            regret::thrown(why, name);
        }
    }

    /// Tells that a link is there, which took from `since` on, by [`regret::now`]. Whether it went before, for each of the reasons.
    pub(crate) fn tell_made(&self, level: usize, exit: u32, since: u64) -> [bool; 3] {
        let name = if regret::ON {
            self.name_of(level, exit)
        } else {
            None
        };
        [Bound::LinkGone, Bound::LinkAsleep, Bound::LinkRun].map(|why| {
            name.is_some_and(|name| {
                let again = regret::needed(why, name);
                let is_known = again.is_known();
                again.took(since);
                is_known
            })
        })
    }

    /// A hash of where an exit is in the ARM code and where it goes, which is the same for a unit that is made again.
    fn name_of(&self, level: usize, exit: u32) -> Option<u64> {
        let (_, unit, pc) = self.exit(level, exit)?;
        let at = displacement_of(&self.code[level].area, exit) - unit.at;
        let word = unit.notes().side.locate(at)?.word;
        Some(regret::hash(&[
            unit.va_page() + 4 * u64::from(word),
            unit.ctx.0.into(),
            pc,
        ]))
    }

    /// The links to a unit, for [`Inner::next_linked`]. There can be tens of thousands, and nobody could refuse the memory for a list of
    /// them.
    pub(crate) fn linked_to(&self, slot: u32) -> [u32; 2] {
        self.placed[slot].links()
    }

    /// The exit of the next one. Until the one after that is asked for, its link may be cut, or go elsewhere or straight, but no other one.
    pub(crate) fn next_linked(&self, links: &mut [u32; 2]) -> Option<u32> {
        let first = links.iter_mut().find(|link| **link != NONE)?;
        let Link { exit, after, .. } = *self.links.get(*first);
        *first = after;
        Some(exit)
    }

    /// Has the exits of a unit ask again that are linked to other pages than its own.
    pub(crate) fn cut_own(&mut self, slot: u32, key: &Key) {
        let level = level(key.ctx);
        for exit in self.exits_of(slot) {
            if self.is_out(level, exit, key) {
                self.ask_again(level, exit, Bound::LinkAsleep);
            }
        }
    }

    /// Whether an exit is linked to another page than this.
    fn is_out(&self, level: usize, exit: u32, key: &Key) -> bool {
        let link = self.link_of(level, exit);
        link.is_some_and(|link| self.placed.of(link.to()).key() != *key)
    }

    /// Whether some exit of a page's unit is linked to another page.
    pub(crate) fn leads_out(&self, slot: u32, key: &Key) -> bool {
        self.exits_of(slot)
            .any(|exit| self.is_out(level(key.ctx), exit, key))
    }

    /// Cuts links from other pages to one, as when it falls asleep, or, if it `parts` with its run, has the straight ones [go to
    /// gates](Inner::bend), but no more than so many. Whether there may be more.
    pub(crate) fn thin(&mut self, key: &Key, most: usize, parts: bool) -> bool {
        let slots = self.pages.get(key).map(|page| slots_of(&page.starts));
        self.thin_some(key, &slots.unwrap_or_default(), most, parts)
    }

    /// The same for some units of the page.
    pub(crate) fn thin_some(&mut self, key: &Key, slots: &[u32], most: usize, parts: bool) -> bool {
        let (level, mut done) = (level(key.ctx), 0);
        for &slot in slots {
            let links = self.linked_to(slot).into_iter();
            for mut linked in links.skip(usize::from(parts)) {
                while linked != NONE {
                    let Link { exit, after, .. } = *self.links.get(linked);
                    let from = self.placed.whose_exit(level, exit);
                    if from.is_none_or(|(_, unit)| unit.key() != *key) {
                        if done == most {
                            return true;
                        }
                        if parts {
                            self.bend(level, exit);
                        } else {
                            self.ask_again(level, exit, Bound::LinkAsleep);
                        }
                        done += 1;
                    }
                    linked = after;
                }
            }
        }
        false
    }

    /// Has the exits that are linked to a unit ask again, but for those of the page `but`: that falls asleep, and without it the
    /// unit goes.
    pub(crate) fn cut_links(&mut self, level: usize, slot: u32, but: Option<&Key>) {
        let why = but.map_or(Bound::LinkGone, |_| Bound::LinkAsleep);
        let mut links = self.linked_to(slot);
        while let Some(exit) = self.next_linked(&mut links) {
            let stays = but.is_some_and(|but| {
                let from = self.placed.whose_exit(level, exit);
                from.is_some_and(|(_, unit)| unit.key() == *but)
            });
            if !stays {
                self.ask_again(level, exit, why);
            }
        }
    }
}
