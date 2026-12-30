//! Whatever others do while a vCPU is at its tables, nobody gets to code that its tables don't lead to: for each way in which a vCPU finds a
//! page and gets a run's mark, at each look that it takes there, and for each two things that others may do then.
//!
//! Two programs have most pages in common. At one address each has a page of its own, and the pages beside it lead there.

use core::cell::RefCell;

use super::*;

/// The page that the second program has another one in place of.
const OTHER: usize = 2;
/// The frame of that.
const OWN: u64 = 100;
/// The word of each page whose unit leads there. That of word 0 leads to the next page.
const THERE: u32 = 8;

/// What others do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Do {
    /// They make room: a page goes, or its unit alone that leads to [`OTHER`].
    Cut(usize),
    CutUnit(usize),
    Sleep(usize),
    /// Another vCPU of the first program comes to a page.
    Comes(usize),
    /// So does one of a third program, which has not all of the pages beside it.
    Parts,
    /// The second program has a page no more, and a `TLBI` names it.
    Ends(usize),
    /// The same, by one for everything.
    EndsAll(usize),
}

/// How the vCPU finds the first page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Way {
    /// It has never been near.
    New,
    /// The same, and its program has no more than the first two of the pages there.
    NewToMost,
    /// It had the marks, a `TLBI` took them, and its tables are as they were.
    Again,
    /// The same, and it gets them back as it comes to a page elsewhere.
    Back,
    /// The same, and since then the page that it lacks has come to the run whose mark it had.
    BackSince,
    /// The page sleeps, and the vCPU has the mark of none beside it.
    Asleep,
    /// The same, but it has had that mark.
    AsleepBesideKnown,
    /// Nobody has the mark of the page's run any more, as the first program has ended.
    Forgotten,
}

/// A program's tables, and what others do as a vCPU is at them for the `left`th time.
struct Looks<'a> {
    own: &'a RefCell<Own>,
    left: usize,
    act: Option<&'a mut dyn FnMut()>,
}

impl Looks<'_> {
    fn comes(&mut self) {
        if self.left == 0
            && let Some(act) = self.act.take()
        {
            act();
        }
        self.left = self.left.saturating_sub(1);
    }
}

impl Walks for Looks<'_> {
    fn look(&mut self, pages: &mut [Asked]) {
        self.comes();
        self.own.borrow_mut().look(pages);
    }

    fn compare(&mut self, looks: &mut [Look]) {
        self.comes();
        self.own.borrow_mut().compare(looks);
    }
}

/// The memory of a cache, for thousands of them one after the other.
struct Room {
    areas: [(NonNull<u8>, usize); 4],
    marks: [&'static MarkSet; 3],
}

impl Room {
    fn new() -> Room {
        Room {
            areas: [1 << 16, 4096, 1 << 12, 4096].map(|len| (memory(len), len)),
            marks: [(); 3].map(|()| marks()),
        }
    }

    /// Another cache, in place of the last one.
    fn bench(&mut self) -> Bench {
        for mark in self.marks.into_iter().flatten() {
            mark.store(0, Ordering::Relaxed);
        }
        let [code, tables, kernel_code, kernel_tables] = self.areas.map(|(at, len)| {
            // SAFETY: the memory is so long and lives for ever, and the cache that had it is gone, as this has it alone again.
            unsafe { at.write_bytes(0, len) };
            // SAFETY: the same.
            unsafe { Area::new(at, at.as_ptr() as u64, len) }.unwrap()
        });
        let at = At(code.run(0));
        let user = Level { code, tables };
        let kernel = Level {
            code: kernel_code,
            tables: kernel_tables,
        };
        let cache = Cache::new(user, kernel, 3, 16).marking(self.marks.into());
        Bench { cache, at }
    }
}

/// What a vCPU may still use.
struct Vcpu {
    seen: Moment,
    /// Where it may return to, or be.
    kept: Vec<Found>,
}

struct World {
    b: Bench,
    marks: [&'static MarkSet; 3],
    /// The first `near` lie side by side, and the others in another table.
    pages: Vec<Key>,
    /// Those of its two words.
    units: RefCell<Vec<[Found; 2]>>,
    owns: [RefCell<Own>; 3],
    cpus: [RefCell<Vcpu>; 3],
    /// What a `TLBI` took from the second program, and what its `dsb` waits for.
    ended: RefCell<Vec<(Key, Moment)>>,
}

impl World {
    /// The first program has all pages, and has linked what it can.
    fn new(room: &mut Room, near: usize, far: usize) -> World {
        let (b, marks) = (room.bench(), room.marks);
        b.cache.quiet(0);
        b.cache.go_to(0, SpaceId(5));
        let pages: Vec<Key> = (0..near + far)
            .map(|n| {
                let va = match n.checked_sub(near) {
                    None => A + n as u64 * PAGE,
                    Some(n) => FAR + n as u64 * PAGE,
                };
                key(n as u64 + 1, va)
            })
            .collect();
        let first = Own {
            pages: pages
                .iter()
                .map(|key| (key.va_page, (key.frame, key.frame)))
                .collect(),
            table: 1,
            ..Own::default()
        };
        let cpus = [(); 3].map(|()| {
            RefCell::new(Vcpu {
                seen: b.cache.now(),
                kept: Vec::new(),
            })
        });
        let owns = [&first; 3].map(|own| RefCell::new(own.again()));
        let world = World {
            b,
            marks,
            pages,
            units: RefCell::default(),
            owns,
            cpus,
            ended: RefCell::default(),
        };
        let (b, pages) = (&world.b, &world.pages);
        for page in 0..pages.len() {
            world.places(page);
        }
        for page in 0..pages.len() {
            let its = [0, THERE].map(|word| world.finds(page, word));
            world.units.borrow_mut().push(its);
        }
        for page in 0..pages.len() {
            world.links(page, 0, (page + 1) % pages.len());
            world.links(page, 1, OTHER);
        }
        let units = world.units.borrow();
        assert_eq!(jump(units[1][0].host + 3), units[OTHER][0].host, "one run");
        // The second one has another page in the place of one.
        let other = key(OWN, pages[OTHER].va_page);
        world.place(&other, 0, &pages[0]);
        let mut second = first.again();
        second.table = 2;
        second
            .pages
            .insert(other.va_page, (other.frame, other.frame));
        let mut third = first.again();
        third.table = 3;
        third.pages.remove(&pages[1].va_page);
        b.cache.quiet(1);
        b.cache.go_to(1, SpaceId(6));
        b.cache.quiet(2);
        b.cache.go_to(2, SpaceId(7));
        world.cpus[0].borrow_mut().kept = units.iter().flatten().copied().collect();
        drop(units);
        for (own, its) in world.owns.iter().zip([first, second, third]) {
            own.replace(its);
        }
        for cpu in &world.cpus {
            cpu.borrow_mut().seen = b.cache.now();
        }
        world
    }

    fn place(&self, key: &Key, word: u32, to: &Key) {
        let to = to.va_page.wrapping_sub(key.va_page).cast_signed();
        let (b, unit) = (&self.b, image(&piece(word, to)));
        b.cache
            .place(*key, b.cache.now(), None, &unit, &b.at)
            .unwrap();
    }

    fn places(&self, page: usize) {
        let (pages, key) = (&self.pages, &self.pages[page]);
        self.place(key, 0, &pages[(page + 1) % pages.len()]);
        self.place(key, THERE, &pages[OTHER]);
    }

    /// The first program's vCPU does.
    fn finds(&self, page: usize, word: u32) -> Found {
        let (cache, own) = (&self.b.cache, &mut *self.owns[0].borrow_mut());
        let found = cache.find_by(0, &self.pages[page], word, cache.now(), own);
        found.unwrap()
    }

    fn links(&self, page: usize, which: usize, to: usize) {
        let units = self.units.borrow();
        let exit = self.b.asked(units[page][which]);
        assert!(self.b.cache.link(exit, units[to][0]));
    }

    /// As the runtime does it before it looks for code.
    fn settles(&self, cpu: usize) {
        let vcpu = &mut *self.cpus[cpu].borrow_mut();
        let now = self.b.cache.now();
        if vcpu.seen != now {
            self.b.cache.quiet(cpu);
            (vcpu.seen, vcpu.kept) = (now, Vec::new());
        }
    }

    /// A vCPU comes to a page, and goes into it if it finds it. `act`: what others do at which of its looks. Whether they did.
    fn comes<'a>(
        &'a self,
        cpu: usize,
        (page, word): (usize, u32),
        act: Option<(usize, &'a mut dyn FnMut())>,
        back: bool,
    ) -> bool {
        self.settles(cpu);
        let (left, act) = act.map_or((0, None), |(left, act)| (left, Some(act)));
        let mut looks = Looks {
            own: &self.owns[cpu],
            left,
            act,
        };
        let cache = &self.b.cache;
        let found = cache.find_by(cpu, &self.pages[page], word, cache.now(), &mut looks);
        if back {
            cache.give_back_taken(cpu, &mut looks);
        }
        let has_acted = looks.act.is_none();
        let vcpu = &mut *self.cpus[cpu].borrow_mut();
        vcpu.kept.extend(found);
        has_acted
    }

    /// Others do something, if the lock that they need is free: the vCPU may have it as it looks.
    fn does(&self, it: Do) {
        let cache = &self.b.cache;
        let all = SpaceId(0)..=SpaceId::GLOBAL;
        if let Do::EndsAll(page) = it {
            let key = self.pages[page];
            self.owns[1].borrow_mut().pages.remove(&key.va_page);
            let moment = cache.forget(None, all, EVERYWHERE);
            self.ended.borrow_mut().push((key, moment));
            return;
        }
        let Some(mut inner) = cache.inner.try_lock() else {
            return;
        };
        match it {
            Do::Cut(page) if inner.pages.contains_key(&self.pages[page]) => {
                cache.cut(&mut inner, self.pages[page], None, Why::Code);
            }
            Do::CutUnit(page) => {
                let [_, unit] = self.units.borrow()[page];
                if inner.live(unit.unit).is_some() {
                    let slots = [unit.unit.slot];
                    cache.cut(&mut inner, self.pages[page], Some(&slots), Why::Code);
                }
            }
            Do::Sleep(page) => {
                if inner
                    .pages
                    .get(&self.pages[page])
                    .is_some_and(|page| !page.asleep)
                {
                    cache.put_to_sleep(&mut inner, self.pages[page]);
                }
            }
            Do::Comes(page) => {
                drop(inner);
                self.comes(0, (page, 0), None, false);
            }
            Do::Parts => {
                drop(inner);
                self.comes(2, (0, 0), None, false);
            }
            Do::Ends(page) => {
                drop(inner);
                let key = self.pages[page];
                self.owns[1].borrow_mut().pages.remove(&key.va_page);
                let moment = cache.unmark(None, key.va_page..=key.va_page);
                self.ended.borrow_mut().push((key, moment));
            }
            Do::Cut(_) | Do::EndsAll(_) => {}
        }
    }

    /// The pages of all units that a vCPU may get to from what it has, without asking anybody.
    fn reaches(&self, cpu: usize) -> BTreeSet<Key> {
        let inner = self.b.cache.inner.lock();
        let area = &inner.code[0].area;
        let (mut seen, mut keys) = (BTreeSet::new(), BTreeSet::new());
        let mut next: Vec<u64> = self.cpus[cpu]
            .borrow()
            .kept
            .iter()
            .map(|its| its.host)
            .collect();
        while let Some(host) = next.pop() {
            let (_, slot) = inner.placed.whose(host).expect("a unit's memory");
            if !seen.insert(slot) {
                continue;
            }
            let unit = inner.placed.of(slot);
            keys.insert(unit.key());
            let to = jump(area.run(unit.at) + 3);
            if read::<1>(to) == [CALL] {
                continue;
            }
            if read::<2>(to) != [0x80, 0xbd] {
                next.push(to);
                continue;
            }
            let (open, _, number) = gate(to);
            let mark = &self.marks[cpu][number.unwrap() as usize];
            if mark.load(Ordering::SeqCst) != 0 {
                next.push(open);
            }
        }
        keys
    }

    /// Nobody gets to a page that its tables don't lead to, unless a `dsb` waits for it.
    fn assert_right(&self, of: &dyn core::fmt::Debug) {
        let cache = &self.b.cache;
        for cpu in 0..3 {
            let keys = self.reaches(cpu);
            let own = self.owns[cpu].borrow();
            for key in keys {
                let leads = own
                    .pages
                    .get(&key.va_page)
                    .is_some_and(|its| its.0 == key.frame);
                let waits = || {
                    let ended = self.ended.borrow();
                    let mut moments = ended.iter().filter(|its| cpu == 1 && its.0 == key);
                    cache.go_in(cpu);
                    let waits =
                        moments.any(|&(_, moment)| cache.who_is_behind(moment).0 & 1 << cpu != 0);
                    cache.come_out(cpu);
                    waits
                };
                assert!(leads || waits(), "vCPU {cpu} gets to {key:x?}: {of:?}");
            }
        }
    }
}

impl Own {
    fn again(&self) -> Own {
        Own {
            pages: self.pages.clone(),
            table: self.table,
            ..Own::default()
        }
    }
}

/// Brings the second program's vCPU to where it finds the first page by `way` next, with `at` looks before others do these things. Whether
/// they did, as there may be fewer looks.
fn goes(room: &mut Room, near: usize, way: Way, at: usize, acts: [Option<Do>; 2]) -> bool {
    let world = World::new(room, near, 2);
    let (cache, far) = (&world.b.cache, near);
    let all = SpaceId(0)..=SpaceId::GLOBAL;
    let comes = |page| _ = world.comes(1, (page, THERE), None, false);
    let sleeps = |page: usize| {
        let mut inner = cache.inner.lock();
        cache.put_to_sleep(&mut inner, world.pages[page]);
    };
    // The second program has none of those behind a page but its own.
    let lacks_from = |page: usize| {
        let lacks = A + (page as u64 + 1) * PAGE..A + near as u64 * PAGE;
        let own = &mut world.owns[1].borrow_mut().pages;
        own.retain(|va, its| !lacks.contains(va) || its.0 == key(OWN, *va).frame);
    };
    match way {
        Way::New => {}
        Way::NewToMost => lacks_from(1),
        Way::Again | Way::Back => {
            [0, 1, far].into_iter().for_each(comes);
            _ = cache.forget(Some(1), all, A..=FAR + PAGE);
        }
        Way::BackSince => {
            world.does(Do::Cut(OTHER));
            [0, 1, far].into_iter().for_each(comes);
            _ = cache.forget(Some(1), all, A..=FAR + PAGE);
            world.settles(0);
            world.places(OTHER);
            let its = [0, THERE].map(|word| world.finds(OTHER, word));
            world.units.borrow_mut()[OTHER] = its;
            for page in [0, far] {
                world.links(page, 1, OTHER);
            }
        }
        Way::Asleep => sleeps(0),
        Way::AsleepBesideKnown => {
            [0, 1].into_iter().for_each(comes);
            _ = cache.forget(Some(1), all, A..=FAR + PAGE);
            sleeps(0);
        }
        Way::Forgotten => {
            // It has none of those that it looks at first.
            lacks_from(0);
            _ = cache.forget(None, all, EVERYWHERE);
            world.settles(0);
        }
    }
    // Twice, as the first time something may go, and then it has nothing to return to.
    let is_back = matches!(way, Way::Back | Way::BackSince);
    if !is_back {
        [far, far].into_iter().for_each(comes);
    }
    let of = (near, way, at, acts);
    world.assert_right(&("before", of));
    let mut act = || acts.into_iter().flatten().for_each(|it| world.does(it));
    let page = if is_back { far } else { 0 };
    let has_acted = world.comes(1, (page, THERE), Some((at, &mut act)), is_back);
    world.assert_right(&of);
    #[cfg(not(feature = "orders"))]
    cache.assert_books(&world.b.at);
    // They all go on.
    for at in [(0, 0), (1, 0), (far, THERE), (0, THERE)] {
        for cpu in 0..3 {
            world.comes(cpu, at, None, false);
            world.assert_right(&("then", of));
        }
    }
    (0..3).for_each(|cpu| cache.quiet(cpu));
    #[cfg(feature = "checks")]
    assert_eq!(cache.look_over_marks(), None, "{of:?}");
    has_acted
}

/// All that others may do, by two and two, at each look of a vCPU that comes by some of the ways.
fn all_go(near: usize, ways: &[Way]) {
    let (far, mut room) = (near, Room::new());
    let pages = [0, 1, OTHER, far];
    let mut all: Vec<Do> = pages
        .into_iter()
        .flat_map(|page| [Do::Cut(page), Do::CutUnit(page), Do::Sleep(page)])
        .collect();
    all.extend([Do::Comes(0), Do::Comes(OTHER), Do::Parts]);
    all.extend([Do::Ends(0), Do::Ends(1), Do::EndsAll(1)]);
    for &way in ways {
        let mut looks = 0;
        for &first in &all {
            for second in all.iter().map(|&it| Some(it)).chain([None]) {
                let mut at = 0;
                while goes(&mut room, near, way, at, [Some(first), second]) {
                    at += 1;
                }
                looks = looks.max(at);
            }
        }
        assert!(looks > 0, "{way:?} takes no look");
    }
}

#[test]
fn whoever_comes_to_a_page_for_the_first_time_gets_to_none_that_it_lacks() {
    all_go(4, &[Way::New]);
}

#[test]
fn whoever_has_marks_again_gets_to_no_page_that_it_lacks() {
    all_go(4, &[Way::Again, Way::Back, Way::BackSince]);
}

#[test]
fn whoever_wakes_a_page_gets_to_none_that_it_lacks() {
    all_go(4, &[Way::Asleep, Way::AsleepBesideKnown]);
}

/// The vCPU looks at some of the pages first, and at the others only if it finds one of these.
#[test]
fn whoever_comes_to_a_page_of_a_large_run_gets_to_none_that_it_lacks() {
    all_go(24, &[Way::New, Way::NewToMost, Way::Forgotten]);
}
