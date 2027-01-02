//! Several vCPUs with `shadow`'s tables on a simulated machine, with an ARM system above them that
//! maps, unmaps and reuses memory: no access may go where ARM's rules say that it can't.
//!
//! `x86` is the machine and `arm` the system. Each seed is another run, the same one every time:
//!
//! - `RACE_SEEDS=100000 cargo nextest run -p mmu --release race` runs more of them, from the seed
//!   `RACE_FROM` on. Without that it is a thousand times `ORDERS_FIRST`, which is another number at each landing.
//! - `RACE_TRACE=1` prints the end of a failing run.
#[cfg(test)]
mod arm;
#[cfg(test)]
mod points;
#[cfg(test)]
mod steps;
#[cfg(test)]
mod x86;

#[cfg(test)]
mod tests {
    use crate::arm::{
        Counts, Guest, LIBRARY, MEMORY_MOVED, Move, Own, PAGES_OF_TABLES, Question, Release, Space,
        Use, WINDOWS, page_of_tables,
    };
    use crate::x86::{Broken, Machine, On, Pending, RESERVED, Random, Rates};
    use el1::wide::Layout;
    use mmu::{Access, Failed, Filled, Hardware, Op, Regime, Shadow, Shape, Tables, walk};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    /// Where the vCPUs' own pages are, four places for each.
    const FRAMES: u64 = 0x4_0000_0000;

    /// A vCPU: `shadow`, used the way the monitor is to use it, and the ARM code on it.
    struct Vcpu<'a> {
        on: On<'a>,
        shadow: Shadow,
        space: usize,
        /// The last space with libraries.
        program: usize,
        /// What the CPU's registers say now, and whether that is the space of its own.
        regime: Regime,
        in_own: bool,
        /// Where the pages of `Guest::own` are, or 0.
        own: [u64; 2],
    }

    impl Vcpu<'_> {
        fn new(on: On<'_>, shape: Shape) -> Vcpu<'_> {
            let mut shadow = Shadow::new(&on, shape, on.cpu, Some(RESERVED));
            let wide = on.step().wide;
            if let Some(layout) = wide {
                let patience = on.step().random.pick(&[0, 2, 10, u32::MAX]);
                shadow.widen(&on, layout, patience);
            }
            let regime = on.step().guest.spaces[0].regime;
            let mut v = Vcpu {
                on,
                shadow,
                space: 0,
                program: on.cpu % 2,
                regime,
                in_own: false,
                own: [0; 2],
            };
            // Another may have closed one of the two by now.
            if !v.enter(on.cpu % 2) {
                assert!(v.enter(1 - on.cpu % 2), "one is always open");
            }
            v
        }

        fn below(&self, n: usize) -> usize {
            self.on.step().random.below(n)
        }

        /// Whether the space was open.
        fn enter(&mut self, space: usize) -> bool {
            let cpu = self.on.cpu;
            let there = self.on.step().guest.go_to(cpu, space);
            let Some(Space { key, regime }) = there else {
                return false;
            };
            let done = self.shadow.enter(&self.on, &regime, key);
            assert_eq!(done, Ok(()));
            self.on.step().guest.arrived(cpu);
            (self.space, self.regime, self.in_own) = (space, regime, false);
            if space != 2 {
                let last = std::mem::replace(&mut self.program, space);
                let differ = self.on.step().guest.have_other_libraries([last, space]);
                // An ARM CPU may have the old ones until it is told, as they are global. Not here, so this asks for more now and then.
                if differ && self.below(2) == 0 {
                    let op = Op::Range {
                        asid: None,
                        va: LIBRARY,
                        len: 1 << 25,
                    };
                    self.shadow.invalidate_here(&self.on, &regime, op);
                }
            }
            true
        }

        /// Between two ARM instructions. One that came while the last was attended to comes before the next instruction too.
        fn boundary(&mut self) {
            while self.on.interrupted() {
                self.shadow.answer(&self.on);
            }
        }

        /// One load or store, to its end or to the fault that ARM raises.
        fn access(&mut self) {
            let (on, cpu, space) = (self.on, self.on.cpu, self.space);
            let (regime, va, write, kind) = {
                let w = &mut *on.step();
                let va = w.guest.address_in(&mut w.random, space);
                let could_be = va >> 63 == 0 && w.random.one_in(w.rates.as_user);
                let kind = w.random.below(if could_be { 4 } else { 3 });
                (w.guest.spaces[space].regime, va, w.random.one_in(2), kind)
            };
            // A program's, the kernel's with PAN and without, and `LDTR` or `STTR`: the ring it is
            // done in, whether that may touch a program's pages, and whose rights ARM asks for.
            let (ring3, ac, user) = [
                (true, false, true),
                (false, false, false),
                (false, true, false),
                (false, true, true),
            ][kind];
            let is_wide = on.step().wide.is_some();
            // PAN is none of the CPU's business in a wide machine.
            let ac = ac && (user || !is_wide);
            let what = Use {
                space,
                va,
                pa: 0,
                write,
                user,
                by_hand: false,
            };
            for _ in 0..300 {
                self.boundary();
                let limited = on.step().broken != Broken::LowEnd;
                let is_others = is_wide && !self.shadow.parts_of((va >> 39) as usize % 512)[0];
                if kind == 3 && limited && (va >= self.shadow.low_end() || is_others) {
                    self.shadow.close(&on);
                    if self.by_hand(&regime, what, false) {
                        return;
                    }
                } else {
                    let found = on.step().translate(cpu, va, write, ring3, ac);
                    if let Some(pa) = found {
                        let pa = pa.wrapping_sub(MEMORY_MOVED);
                        Self::reach(on, Use { pa, ..what });
                        return;
                    }
                }
                if self.shadow.has_device(va) && self.by_hand(&regime, what, kind == 1) {
                    return;
                }
                match self.fill(va, write, user, kind == 1) {
                    Ok(Filled::Mapped) => {}
                    Ok(Filled::ByHand(_)) => {
                        if self.by_hand(&regime, what, kind == 1) {
                            return;
                        }
                    }
                    Err(_) => {
                        let plan = {
                            let w = &mut *on.step();
                            let maps = !w.random.one_in(3);
                            maps.then(|| w.guest.plan_for(&mut w.random, space, va))
                        };
                        let Some(plan) = plan.flatten() else {
                            return;
                        };
                        self.store_all(&plan.stores);
                        if let Some(change) = plan.change {
                            self.invalidate(change);
                            self.finish(&[(change, false)]);
                        }
                    }
                }
            }
            on.step().fail("an access never gets done");
        }

        /// The access by the monitor, through a walk of its own or one that `shadow` knows. False if that finds a fault.
        fn by_hand(&mut self, regime: &Regime, what: Use, pan: bool) -> bool {
            let on = self.on;
            let access = if what.write {
                Access::Write
            } else {
                Access::Read
            };
            let done = |shadow: &Shadow, on: &On<'_>| {
                let known = shadow
                    .device(on, regime, what.va, (what.write, what.user, pan))
                    .copied();
                on.step().guest.counts.known += u64::from(known.is_some());
                let leaf = known.map_or_else(
                    || {
                        let leaf = walk(on, regime, what.va, what.user)?;
                        leaf.check(access, what.user, pan).map(|()| leaf)
                    },
                    Ok,
                );
                if let Ok(leaf) = leaf {
                    let (pa, by_hand) = (leaf.at(what.va), true);
                    let mut w = on.machine.world();
                    if w.broken == Broken::ByHand || known.is_some() && w.random.one_in(4) {
                        // The host takes the CPU away now, or it takes hundreds of runs until one shows it. And a device may take its time.
                        w.cpus[on.cpu].stalled_until = w.steps + 2000;
                    }
                    drop(w);
                    Self::reach(
                        *on,
                        Use {
                            pa,
                            by_hand,
                            ..what
                        },
                    );
                }
                leaf.is_ok()
            };
            if on.step().broken == Broken::ByHand {
                done(&self.shadow, &on)
            } else {
                self.shadow.by_hand_with(&on, |shadow, on| done(shadow, on))
            }
        }

        /// The access itself, some time after its address was translated.
        fn reach(on: On<'_>, what: Use) {
            let mut w = on.step();
            if what.write {
                w.push(on.cpu, Pending::Data(what));
            } else {
                w.used(on.cpu, &what);
            }
        }

        fn fill(&mut self, va: u64, write: bool, user: bool, pan: bool) -> Result<Filled, Failed> {
            let (on, cpu) = (self.on, self.on.cpu);
            let access = if write { Access::Write } else { Access::Read };
            let regime = {
                let mut w = on.step();
                let regime = w.guest.spaces[self.space].regime;
                let answers = Vec::new();
                w.ask(
                    cpu,
                    Question {
                        regime,
                        va,
                        access,
                        user,
                        pan,
                        answers,
                    },
                );
                regime
            };
            let result = self.shadow.fill(&on, &regime, va, access, user, pan);
            let mut w = on.step();
            match result {
                Ok(Filled::Mapped) => w.answered(cpu, None),
                Ok(Filled::ByHand(leaf)) => w.answered(cpu, Some(&Ok(leaf))),
                Err(Failed::Arm(fault)) => {
                    w.guest.counts.faults += 1;
                    w.answered(cpu, Some(&Err(fault)));
                }
                Err(other) => w.fail(&format!("fill: {other:?}")),
            }
            result
        }

        /// Looks where an address leads, and does nothing there.
        fn look(&mut self) {
            let (on, access, user) = (self.on, Access::Read, self.below(2) == 0);
            let (regime, va) = {
                let w = &mut *on.step();
                let va = w.guest.address_in(&mut w.random, self.space);
                (w.guest.spaces[self.space].regime, va)
            };
            on.step().ask(
                on.cpu,
                Question {
                    regime,
                    va,
                    access,
                    user,
                    pan: false,
                    answers: Vec::new(),
                },
            );
            // Between two reads of one walk a table goes and is another one, which takes many steps.
            let is_slow = self.below(4) == 0;
            on.step().cpus[on.cpu].is_slow = is_slow;
            let look = |on: &On<'_>| {
                let leaf = walk(on, &regime, va, user)?;
                leaf.check(access, user, false).map(|()| leaf)
            };
            let found = if on.step().broken == Broken::Look {
                look(&on)
            } else {
                self.shadow.look(&on, look)
            };
            let mut w = on.step();
            w.cpus[on.cpu].is_slow = false;
            w.answered(on.cpu, Some(&found));
        }

        fn store_all(&mut self, stores: &[Pending]) {
            let page = |store: &Pending| match store {
                Pending::Table(at, _) => page_of_tables(*at),
                _ => None,
            };
            for same in stores.chunk_by(|a, b| page(a) == page(b)) {
                // A run's entries are alike, so others need not get between any two of them.
                for some in same.chunks(8) {
                    match some[0] {
                        Pending::Table(at, _) => self.store_tables(at, some),
                        _ => self.push_all(some),
                    }
                }
            }
        }

        fn push_all(&self, stores: &[Pending]) {
            let mut w = self.on.step();
            for store in stores {
                w.push(self.on.cpu, store.clone());
            }
        }

        /// Stores to one page of ARM's tables, the first one to `at`, by any of the ways that lead there.
        fn store_tables(&mut self, at: u64, stores: &[Pending]) {
            let on = self.on;
            let has_low = !self.in_own && self.space != 2;
            let va = WINDOWS[self.below(if has_low { 3 } else { 2 })] + (at - 0x1000_0000);
            let mut by_hand = self.below(4) == 0;
            for _ in 0..300 {
                self.boundary();
                if by_hand {
                    let regime = self.regime;
                    self.shadow.by_hand_with(&on, |shadow, h| {
                        let leaf = walk(h, &regime, va, false).expect("the tables are mapped");
                        assert_eq!(leaf.at(va), at);
                        if h.step().broken != Broken::Writes {
                            shadow.writes(h, at);
                        }
                        let mut w = h.step();
                        stores.iter().for_each(|s| w.push(h.cpu, s.clone()));
                    });
                    return;
                }
                {
                    let mut w = on.step();
                    if let Some(pa) = w.translate(on.cpu, va, true, false, true) {
                        if pa != at + MEMORY_MOVED {
                            w.fail("a store to a table goes elsewhere");
                        }
                        // The next one that compares this table would find that nobody has written there.
                        if w.keepers(at) == w.cpus.len() as u64 {
                            w.fail("a store to a table goes unseen");
                        }
                        stores.iter().for_each(|s| w.push(on.cpu, s.clone()));
                        return;
                    }
                }
                let regime = self.regime;
                let filled = self
                    .shadow
                    .fill(&on, &regime, va, Access::Write, false, false);
                by_hand = matches!(filled, Ok(Filled::ByHand(_)));
                assert!(filled.is_ok(), "{filled:?}");
            }
            on.step().fail("a store to a table never gets done");
        }

        fn invalidate(&mut self, change: usize) {
            let ops = {
                let w = &mut *self.on.step();
                let ops = w.guest.invalidations(&mut w.random, change);
                w.note(|| format!("cpu {}: change {change}: {ops:x?}", self.on.cpu));
                ops
            };
            for op in ops {
                self.shadow.invalidate(&self.on, op);
            }
        }

        /// Changes ARM's tables a few times, each with its `TLBI`, and one `dsb` for all.
        fn change_tables(&mut self) {
            let many = match self.below(12) {
                0 => 12,
                1..=3 => 3,
                _ => 1,
            };
            let mut changes = Vec::new();
            for _ in 0..many {
                let plan = {
                    let w = &mut *self.on.step();
                    // Now and then what another vCPU has begun and not finished.
                    if let Some(other) = w.guest.unfinished_change(&mut w.random)
                        && w.random.one_in(2)
                    {
                        changes.push((other, true));
                        None
                    } else {
                        w.guest.plan(&mut w.random)
                    }
                };
                if let Some(plan) = plan {
                    self.store_all(&plan.stores);
                    changes.extend(plan.change.map(|change| (change, false)));
                    if let Some(change) = plan.change {
                        self.invalidate(change);
                    }
                } else if let Some((other, true)) = changes.last().copied() {
                    self.invalidate(other);
                }
                if self.below(8) == 0 {
                    self.access();
                }
                if self.below(4) == 0 {
                    let had = self.shadow.unfinished();
                    let done = self.shadow.finish_alone(&self.on);
                    self.on.step().guest.counts.alone += u64::from(had && done);
                }
            }
            if self.below(20) == 0 {
                for _ in 0..self.below(40) {
                    let op = {
                        let w = &mut *self.on.step();
                        w.guest.any_invalidation(&mut w.random)
                    };
                    self.shadow.invalidate(&self.on, op);
                }
            }
            self.finish(&changes);
        }

        /// The `dsb`, and what the ARM system does once it has returned. Of each change: whether another
        /// vCPU began it.
        fn finish(&mut self, changes: &[(usize, bool)]) {
            if self.below(2) != 0 || !self.shadow.finish_alone(&self.on) {
                self.shadow.finish(&self.on, 0);
            }
            assert!(!self.shadow.unfinished());
            for &(change, joined) in changes {
                let stores = {
                    let w = &mut *self.on.step();
                    let before = w.guest.counts.changes;
                    let stores = w.guest.finished(&mut w.random, change);
                    w.note(|| format!("cpu {}: change {change} is finished", self.on.cpu));
                    w.guest.counts.joined += u64::from(joined && w.guest.counts.changes != before);
                    stores
                };
                self.store_all(&stores);
            }
        }

        /// The monitor's other wait: until all others have let go of something that is not a table, such
        /// as code. Each of them may be waiting for this one in `finish` at the same time.
        fn wait_for_all(&mut self) {
            let (on, cpu) = (self.on, self.on.cpu);
            let before: Vec<u64> = {
                let mut w = on.step();
                w.cpus.iter_mut().for_each(|c| c.interrupt = true);
                w.cpus.iter().map(|c| c.quiet).collect()
            };
            for (other, before) in before.into_iter().enumerate().filter(|(n, _)| *n != cpu) {
                loop {
                    let mut w = on.step();
                    w.cpus[cpu].quiet += 1;
                    if w.cpus[other].away || w.cpus[other].quiet > before {
                        break;
                    }
                    let answers = w.broken != Broken::OtherWait;
                    drop(w);
                    if answers {
                        self.shadow.answer(&on);
                    }
                    on.pause();
                }
            }
        }

        /// Moves a page that this vCPU alone uses, and tells no other: as a kernel's window to a page for each
        /// CPU, or a program that has run on one. If the tables of that program are not in use, no ARM CPU
        /// walks them. So a kernel may do the `TLBI` before it writes them, and says nothing then.
        fn change_own(&mut self) {
            let (on, before) = (self.on, self.space);
            let (own, pages) = on.step().guest.own[on.cpu];
            let outside = on.step().guest.spaces[before].regime;
            let which = self.below(2);
            if !self.may_move(on.cpu, which) {
                return;
            }
            let (page, of_program) = (pages[which], which == 0);
            for _ in 0..=self.below(3) {
                let to = FRAMES + (on.cpu * 4 + self.below(4)) as u64 * 0x4000;
                let write = [Pending::Table(page.entry, page.at(to))];
                let (first, apart) = (of_program && self.below(2) == 0, self.below(2) == 0);
                if of_program {
                    self.enter_own(&own);
                    if self.own[which] != 0 && self.below(2) == 0 {
                        self.reach_own(&own.regime, page.va, self.own[which]);
                    }
                    if first || apart {
                        assert!(self.enter(before));
                    }
                }
                if !first {
                    self.store_all(&write);
                }
                let range = |asid| {
                    let (va, len) = (page.va, 0x4000);
                    Op::Range { asid, va, len }
                };
                let op = match self.below(4) {
                    0 => Op::All,
                    1 if of_program => Op::Space(own.key.asid),
                    2 => range(None),
                    _ => range(Some(own.key.asid)),
                };
                let inside = of_program && !first && !apart;
                let regime = if inside { &own.regime } else { &outside };
                self.shadow.invalidate_here(&on, regime, op);
                if first {
                    self.store_all(&write);
                }
                self.own[which] = to;
                if of_program {
                    self.enter_own(&own);
                    self.reach_own(&own.regime, page.va, to);
                    assert!(self.enter(before));
                } else {
                    self.reach_own(&outside, page.va, to);
                }
            }
            self.push_all(&[Pending::Release(Release::Own(on.cpu, which, None))]);
        }

        fn may_move(&self, cpu: usize, which: usize) -> bool {
            let mut w = self.on.step();
            let state = &mut w.guest.moves[cpu][which];
            let may = *state == Move::Anybody;
            if may {
                *state = Move::Busy;
            }
            may
        }

        /// Moves the own page of another vCPU, and leaves the `TLBI` to that one.
        fn move_others(&mut self) {
            let cpus = self.on.step().cpus.len();
            let (cpu, which) = (self.below(cpus), self.below(2));
            if cpu == self.on.cpu || !self.may_move(cpu, which) {
                return;
            }
            let page = self.on.step().guest.own[cpu].1[which];
            let to = FRAMES + (cpu * 4 + self.below(4)) as u64 * 0x4000;
            self.store_all(&[
                Pending::Table(page.entry, page.at(to)),
                Pending::Release(Release::Own(cpu, which, Some(to))),
            ]);
        }

        /// Another vCPU has moved a page of this one's own, and said so.
        fn follow_moves(&mut self) {
            let (on, before) = (self.on, self.space);
            for which in 0..2 {
                let Move::Told(to) = on.step().guest.moves[on.cpu][which] else {
                    continue;
                };
                let (own, pages) = on.step().guest.own[on.cpu];
                let Own { va, .. } = pages[which];
                if which == 0 {
                    self.enter_own(&own);
                }
                let regime = self.regime;
                let range = Op::Range {
                    asid: None,
                    va,
                    len: 0x4000,
                };
                let op = if self.below(3) == 0 { range } else { Op::All };
                self.shadow.invalidate_here(&on, &regime, op);
                self.own[which] = to;
                self.reach_own(&regime, va, to);
                if which == 0 {
                    assert!(self.enter(before));
                }
                let mut w = on.step();
                w.guest.counts.moved += 1;
                w.guest.moves[on.cpu][which] = Move::Anybody;
            }
        }

        fn enter_own(&mut self, own: &Space) {
            let done = self.shadow.enter(&self.on, &own.regime, own.key);
            assert_eq!(done, Ok(()));
            (self.regime, self.in_own) = (own.regime, true);
        }

        /// A load that has to reach the page at `pa`.
        fn reach_own(&mut self, regime: &Regime, va: u64, pa: u64) {
            for _ in 0..300 {
                self.boundary();
                let on = self.on;
                let found = on.step().translate(on.cpu, va, false, false, false);
                if let Some(found) = found {
                    if found.wrapping_sub(MEMORY_MOVED) != pa {
                        on.step()
                            .fail("a CPU's own page is where it was before its TLBI");
                    }
                    return;
                }
                let filled = self
                    .shadow
                    .fill(&on, regime, va, Access::Read, false, false);
                // As the kernel's own pages of the low half are in a wide machine.
                if let Ok(Filled::ByHand(leaf)) = filled
                    && on.step().wide.is_some()
                {
                    if leaf.at(va) != pa {
                        on.step()
                            .fail("a CPU's own page is found where it was before its TLBI");
                    }
                    return;
                }
                assert_eq!(filled, Ok(Filled::Mapped));
            }
            self.on.step().fail("a load never gets done");
        }

        fn enter_any(&mut self) {
            let spaces = self.on.step().guest.spaces.len();
            let space = self.below(spaces);
            self.enter(space);
        }

        /// The CPU loads into its TLB what its tables have for some of the pages that all vCPUs keep: it can't write there.
        fn look_at_kept(&self) {
            let mut w = self.on.step();
            let kept = w.kept_by_all();
            for _ in 0..kept.len().min(8) {
                let at = 0x1000_0000 + ((kept[w.random.below(kept.len())] as u64) << 12);
                for window in WINDOWS {
                    let to = window + (at - 0x1000_0000);
                    let reached = w.translate(self.on.cpu, to, true, false, true);
                    if reached == Some(at + MEMORY_MOVED) {
                        w.fail("a table that all vCPUs keep can be written");
                    }
                }
            }
        }

        /// Reads some entries of a table, and before and behind them what stands for its page. If that is still what one of them found
        /// before he read, no CPU has seen another entry since: nobody has to read them. A page that not all vCPUs keep has no such word.
        fn look_by_word(&self) {
            const MOST: usize = 16;
            let on = self.on;
            let (shape, page, entries) = {
                let w = &mut *on.step();
                let pages = w.kept_by_some();
                if pages.is_empty() {
                    return;
                }
                let page = pages[w.random.below(pages.len())];
                let mut entries = w.entries_of(page);
                while entries.len() > MOST {
                    let which = w.random.below(entries.len());
                    entries.swap_remove(which);
                }
                (w.shape, page, entries)
            };
            let at = 0x1000_0000 + ((page as u64) << 12);
            let first = mmu::unwritten(&on, &shape, at);
            let now: Vec<_> = entries.into_iter().map(|at| (at, on.read(at))).collect();
            // Before the second look at the word, as in the cache. Behind that another CPU may note under the old word what it read behind a write.
            let noted = on.step().noted.get(&page).cloned();
            let then = mmu::unwritten(&on, &shape, at);
            let mut w = on.step();
            // What he read himself is as old as the first look at the word: others may have written, and all kept the page again, before the second.
            let is_known = |word| first == Some(word) && then == Some(word);
            if let Some((_, noted)) = noted.filter(|(word, _)| is_known(*word)) {
                let was = |(at, entry): &(u64, _)| noted.get(at).filter(|was| *was != entry);
                let other = now.iter().find_map(|it| Some((it.0, *was(it)?, it.1)));
                w.guest.counts.by_word += 1;
                if let Some((at, was, is)) = other {
                    let what = format!(
                        "a table was written, and its page's word is the same: {then:x?}, at {at:#x} was {was:x?} and is {is:x?}"
                    );
                    w.fail(&what);
                }
            }
            if let Some(word) = first {
                w.note_table(page, word, now);
            }
        }

        /// Whether each of its frames can be found again. No moment passes.
        fn look_at_books(&self) {
            let mut w = self.on.machine.world();
            let books = {
                let cpu = self.on.cpu;
                self.shadow
                    .check_tables(w.frames_at(cpu), |word| w.load(cpu, word))
            };
            if let Err(wrong) = books {
                w.fail(&wrong);
            }
        }

        fn act(&mut self) {
            self.boundary();
            self.look_at_kept();
            if self.below(4) == 0 {
                self.look_by_word();
            }
            self.follow_moves();
            let dice = self.below(8);
            if dice < self.on.step().rates.all {
                let regime = self.regime;
                self.shadow.invalidate_here(&self.on, &regime, Op::All);
            }
            match self.below(40) {
                0..=2 => {
                    self.enter_any();
                }
                24..=26 if self.on.step().guest.turns_over => {
                    self.enter_any();
                }
                3..=14 => self.change_tables(),
                15 => {
                    self.shadow.sleep(&self.on);
                    self.on.step().cpus[self.on.cpu].away = true;
                    for _ in 0..self.below(30) {
                        self.on.pause();
                    }
                    self.on.step().cpus[self.on.cpu].away = false;
                    self.shadow.wake(&self.on);
                }
                16 if self.below(4) == 0 => self.shadow.drop_all(&self.on),
                17 => {
                    let op = {
                        let w = &mut *self.on.step();
                        w.guest.any_invalidation(&mut w.random)
                    };
                    let regime = self.on.step().guest.spaces[self.space].regime;
                    self.shadow.invalidate_here(&self.on, &regime, op);
                }
                20 => self.wait_for_all(),
                24..=26 => self.look(),
                21 => self.change_own(),
                22 | 23 => self.move_others(),
                // The page that the ARM kernel has just been asked for, before the program is back.
                18 | 19 => {
                    let va = {
                        let w = &mut *self.on.step();
                        w.guest.any_address(&mut w.random)
                    };
                    let _ = self.fill(va, false, true, false);
                }
                _ => self.access(),
            }
        }
    }

    /// One run. What went wrong, or how much happened.
    fn run(
        seed: u64,
        wide: Option<Layout>,
        broken: Broken,
        trace: bool,
    ) -> Result<(Counts, u64), String> {
        let mut random = Random(seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
        let shape = Shape {
            cpus: 2 + random.below(3),
            frames: random.pick(&[16, 17, 20, 30, 100]),
            sets: 2 + random.below(3),
            log: random.pick(&[4, 16, 64]),
            pages: PAGES_OF_TABLES,
            settled: random.pick(&[1, 1, 2]),
            slice: random.pick(&[1, 1, 4, 256]),
        };
        let rates = Rates {
            switch: random.pick(&[2, 6, 20, 60]),
            drain: random.pick(&[1, 3, 10, 40]),
            speculate: random.pick(&[2, 5, 20]),
            stall: random.pick(&[3000, 20_000, 1_000_000]),
            hold: random.pick(&[2, 10, 50]),
            interrupt: random.pick(&[1, 3]),
            as_user: random.pick(&[1, 5, 40]),
            all: random.pick(&[0, 3, 8]),
        };
        let spaces = 2 + random.below(3);
        let guest = Guest::new(&mut random, spaces, shape.cpus);
        let (tables, tags) = (guest.first_tables(), random.one_in(2));
        let machine = Machine::new(random, rates, broken, tags, shape, guest);
        (machine.world().tables, machine.world().wide) = (tables, wide);
        if trace {
            machine.world().trace = Some(std::collections::VecDeque::new());
        }
        let end = machine.run(|on| {
            let mut v = Vcpu::new(on, shape);
            for _ in 0..40 {
                v.act();
                v.look_at_books();
            }
            // A program that only runs on: nothing but a request makes it look into the log.
            on.step().through += 1;
            while on.step().through < shape.cpus {
                v.boundary();
                on.pause();
            }
            v.shadow.sleep(&on);
            on.step().cpus[on.cpu].away = true;
        });
        let w = machine.world();
        if end.is_err() && trace {
            println!("{shape:?} {rates:?} tags {tags} spaces {spaces}");
            for line in w.trace.iter().flatten() {
                println!("{line}");
            }
        }
        let [kept, written] = w.kept();
        let counts = Counts {
            kept,
            written,
            given_up: w.given_up as u64,
            ..w.guest.counts
        };
        end.map(|()| (counts, w.steps))
    }

    fn setting(name: &str, otherwise: u64) -> u64 {
        let text = std::env::var(name).ok();
        text.map_or(otherwise, |text| text.parse().unwrap())
    }

    /// The first seed, and how many.
    pub(crate) fn seeds() -> (u64, u64) {
        let from = setting("RACE_FROM", 1000 * setting("ORDERS_FIRST", 0));
        (from, setting("RACE_SEEDS", 1000))
    }

    /// Failed runs by what went wrong: how many, and the first seed.
    type Failures = BTreeMap<String, (u64, u64)>;

    /// Runs `count` seeds on all cores, or until one fails unless `all` are to run.
    fn search(
        from: u64,
        count: u64,
        wide: Option<Layout>,
        broken: Broken,
        all: bool,
    ) -> (Failures, Counts, u64) {
        let next = AtomicU64::new(from);
        let result = Mutex::new((Failures::new(), Counts::default(), 0));
        let threads = std::thread::available_parallelism().map_or(1, usize::from);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    loop {
                        let seed = next.fetch_add(1, Relaxed);
                        if seed >= from + count {
                            return;
                        }
                        let end = run(seed, wide, broken, false);
                        let mut result = result.lock().unwrap();
                        match end {
                            Ok((counts, steps)) => {
                                result.1.add(&counts);
                                result.2 += steps;
                            }
                            Err(why) => {
                                let kind = why.split(':').next().unwrap().to_owned();
                                let (many, first) = result.0.entry(kind).or_insert((0, seed));
                                *many += 1;
                                *first = seed.min(*first);
                                if !all {
                                    next.store(u64::MAX / 2, Relaxed);
                                }
                            }
                        }
                    }
                });
            }
        });
        result.into_inner().unwrap()
    }

    #[test]
    fn no_access_goes_where_a_finished_dsb_forbids() {
        look_for_one_that_does(None);
    }

    #[test]
    fn no_access_of_a_wide_machine_does_either() {
        look_for_one_that_does(Some(Layout::FIRST));
    }

    #[test]
    fn nor_does_one_in_the_second_layout() {
        look_for_one_that_does(Some(Layout::SECOND));
    }

    #[test]
    fn nor_does_one_whose_programs_clash_with_the_kernel() {
        look_for_one_that_does(Some(Layout::CLASHING));
    }

    fn look_for_one_that_does(wide: Option<Layout>) {
        let (from, count) = seeds();
        let (failures, counts, steps) = search(
            from,
            count,
            wide,
            Broken::Nothing,
            setting("RACE_ALL", 0) != 0,
        );
        println!("{count} runs, {steps} steps, {counts:?}");
        if setting("RACE_TRACE", 0) != 0 {
            for (_, seed) in failures.values() {
                let _ = run(*seed, wide, Broken::Nothing, true);
            }
        }
        assert!(
            failures.is_empty(),
            "how many, and the first: {failures:#?}"
        );
        // What never happens is not looked at.
        assert!(
            count < 1000 || counts.shapes.iter().all(|&many| many > 0),
            "{:?}",
            counts.shapes
        );
        assert!(count < 1000 || counts.by_word > 0);
    }

    /// The run above is worth something only if it notices when what it stands on gives way.
    #[test]
    fn a_machine_that_breaks_its_word_is_noticed() {
        for broken in [
            Broken::Fence,
            Broken::Forget,
            Broken::ForgetSpace,
            Broken::ForgetAll,
            Broken::Keep,
            Broken::Request,
            Broken::ByHand,
            Broken::Look,
            Broken::OtherWait,
            Broken::StoreOrder,
            Broken::LowEnd,
            Broken::Held,
            Broken::Writes,
            Broken::Tops,
        ] {
            let wide = (broken == Broken::Tops).then_some(Layout::CLASHING);
            let (failures, ..) = search(0, 20_000, wide, broken, false);
            println!("{broken:?}: {failures:?}");
            assert!(!failures.is_empty(), "{broken:?} went unnoticed");
        }
    }
}
