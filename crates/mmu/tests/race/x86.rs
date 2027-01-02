//! A machine of a few x86 CPUs, as weak as the manuals let it be.
//!
//! Each CPU is a thread, and one runs at a time: every entry to the hardware may hand on to another,
//! as a seeded choice says, so a seed always gives the same run. Around the program the hardware does
//! at any moment what it may:
//!
//! - Stores wait in the CPU's own buffer and leave it in order. Only the CPU itself sees them there.
//!   The stores of one `clear` or `copy` come in any order.
//! - A CPU loads any translation into its TLB that its tables give, asked or not, by itself. It also
//!   keeps pointers to lower tables and starts from them later. Whether its walks see its own waiting
//!   stores is another choice, one for the whole run.
//! - A TLB with two entries for an address uses either.
//! - An interrupt arrives late, and a CPU may stand still for a long time, as the host may stop it.
use crate::arm::{Guest, Use};
use el1::wide::Layout;
use mmu::{Hardware, Shape, Tables};
use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

pub(crate) struct Random(pub(crate) u64);
impl Random {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }
    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    pub(crate) fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
    pub(crate) fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
    fn shuffle<T>(&mut self, all: &mut [T]) {
        for n in (1..all.len()).rev() {
            all.swap(n, self.below(n + 1));
        }
    }
}

/// What the machine, or the monitor around `shadow`, gets wrong on purpose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Broken {
    Nothing,
    /// A full barrier isn't one.
    Fence,
    /// `INVLPG` does nothing; so with the other two.
    Forget,
    ForgetSpace,
    ForgetAll,
    /// The TLB keeps what it has under a tag when it was told not to.
    Keep,
    /// Requests are lost.
    Request,
    /// Accesses by hand are not announced.
    ByHand,
    /// Whoever only looks at the tables doesn't ask whether a `TLBI` came meanwhile.
    Look,
    /// The monitor's other waits do not answer for the tables meanwhile.
    OtherWait,
    /// Stores become visible in any order.
    StoreOrder,
    /// Units do `LDTR` and `STTR` whatever `Shadow::low_end` says.
    LowEnd,
    /// Who was asked counts as off its CPU wherever it is.
    Held,
    /// Nobody says it when ARM's tables are written by hand.
    Writes,
    /// What is forgotten with one of a program's two top tables in use stays under the tag of the other one.
    Tops,
}

/// How often things happen: one in so many steps.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rates {
    pub(crate) switch: usize,
    pub(crate) drain: usize,
    pub(crate) speculate: usize,
    pub(crate) stall: usize,
    /// Of the switches, those after which the one that ran is slow to come back.
    pub(crate) hold: usize,
    pub(crate) interrupt: usize,
    /// Of the accesses that could be `LDTR` or `STTR`, those that are.
    pub(crate) as_user: usize,
    /// Before how many of 8 actions there is a `TLBI` of all for one vCPU.
    pub(crate) all: usize,
}

/// A store that others don't see yet.
#[derive(Clone, Debug)]
pub(crate) enum Pending {
    /// To a word of the monitor's.
    Word(usize, u64),
    /// To ARM's page tables.
    Table(u64, u64),
    /// To a page of the ARM system's.
    Data(Use),
    /// Of the ARM system's software, to a lock or a flag: what the test does when others see it.
    Release(crate::arm::Release),
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    va: u64,
    bits: u32,
    pa: u64,
    write: bool,
    user: bool,
    global: bool,
    tag: u16,
}

/// That the table of `level` for the addresses at `va` is at `table`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pointer {
    va: u64,
    level: u32,
    table: u64,
    tag: u16,
}

pub(crate) struct Cpu {
    pub(crate) buffer: VecDeque<Pending>,
    tlb: Vec<Entry>,
    pointers: Vec<Pointer>,
    root: Option<u64>,
    tag: u16,
    /// The top frame and the tag for EL1 and for EL0, if that has its own; for which of them something was forgotten with the other in
    /// use; and whether EL0's is in use.
    tops: [Option<(u64, u16)>; 2],
    stale: [bool; 2],
    is_users: bool,
    pub(crate) interrupt: bool,
    /// It is off its CPU, between two ARM instructions if nobody says [otherwise](On::goes_off).
    held: bool,
    /// It is in the monitor, on its way to the next ARM instruction. An interrupt that waits comes before that one.
    inside: bool,
    /// Somebody relies on one of the two, so the interrupt comes before the next instruction.
    known: bool,
    done: bool,
    pub(crate) stalled_until: u64,
    /// It is in the middle of something that others are to have time to change.
    pub(crate) is_slow: bool,
    /// How often it has let go of all but tables, as of translated code, and whether it holds none of
    /// that for now.
    pub(crate) quiet: u64,
    pub(crate) away: bool,
    /// The line of `shadow` that waited last.
    waits_at: u32,
}

impl Cpu {
    /// It has no CPU and an interrupt to take.
    pub(crate) fn is_off(&self) -> bool {
        self.held && self.interrupt
    }
}

/// Where the monitor's words are in physical memory.
const WORDS_AT: u64 = 1 << 44;
const STORES: usize = 64;
/// A run with more steps than this is taken to hang.
const LIMIT: u64 = 400_000;
/// The top-level entry that belongs to the monitor.
pub(crate) const RESERVED: (usize, u64) = (300, 0x7777_7000 | 3);

pub(crate) struct World {
    /// Something is added to each of the ARM system's addresses: docs/interfaces/wide-machines.md, section 8.
    pub(crate) wide: Option<Layout>,
    pub(crate) random: Random,
    pub(crate) rates: Rates,
    pub(crate) broken: Broken,
    tags: bool,
    /// The CPU's own walks see its waiting stores.
    pub(crate) forwards: bool,
    pub(crate) shape: Shape,
    words: Vec<u64>,
    /// Of pages of ARM's tables, the word that somebody found last, and some entries that he read behind it.
    pub(crate) noted: HashMap<usize, (u64, HashMap<u64, Option<u64>>)>,
    /// ARM's page tables; a word that was never written is 0.
    pub(crate) tables: HashMap<u64, u64>,
    pub(crate) cpus: Vec<Cpu>,
    pub(crate) guest: Guest,
    turn: usize,
    /// How many CPUs have done all they had to do.
    pub(crate) through: usize,
    pub(crate) steps: u64,
    /// Words of ARM's tables that were read.
    pub(crate) reads: u64,
    /// How often a high half went as it had too many frames.
    pub(crate) given_up: usize,
    pub(crate) failed: Option<String>,
    /// Whether [`Machine::run`] will tell what went wrong.
    is_run: bool,
    pub(crate) trace: Option<VecDeque<String>>,
}

pub(crate) struct Machine {
    world: Mutex<World>,
    turns: Vec<Condvar>,
}

/// Ends a thread whose run has failed, without a message.
pub(crate) struct Stopped;

/// A CPU, as the code that runs on it sees it.
#[derive(Clone, Copy)]
pub(crate) struct On<'a> {
    pub(crate) machine: &'a Machine,
    pub(crate) cpu: usize,
}

/// The words as a vCPU finds them at the start. A frame that has not been in use holds entries that lead astray.
fn words(shape: &Shape) -> Vec<u64> {
    let mut words = vec![0; shape.words()];
    for pool in (0..shape.cpus).map(|cpu| shape.pool(cpu)) {
        let frames = &mut words[pool..pool + shape.frames * 512];
        frames
            .iter_mut()
            .step_by(61)
            .for_each(|word| *word = WORDS_AT | 7);
    }
    words
}

impl Machine {
    pub(crate) fn new(
        mut random: Random,
        rates: Rates,
        broken: Broken,
        tags: bool,
        shape: Shape,
        guest: Guest,
    ) -> Machine {
        let cpus = (0..shape.cpus).map(|_| Cpu {
            buffer: VecDeque::new(),
            tlb: Vec::new(),
            pointers: Vec::new(),
            root: None,
            tag: 0,
            tops: [None; 2],
            stale: [false; 2],
            is_users: false,
            interrupt: false,
            held: false,
            inside: true,
            known: false,
            done: false,
            stalled_until: 0,
            is_slow: false,
            quiet: 0,
            away: false,
            waits_at: 0,
        });
        Machine {
            turns: (0..shape.cpus).map(|_| Condvar::new()).collect(),
            world: Mutex::new(World {
                wide: None,
                forwards: random.one_in(2),
                random,
                rates,
                broken,
                tags,
                shape,
                words: words(&shape),
                noted: HashMap::new(),
                tables: HashMap::new(),
                cpus: cpus.collect(),
                guest,
                turn: 0,
                through: 0,
                steps: 0,
                given_up: 0,
                reads: 0,
                failed: None,
                is_run: false,
                trace: None,
            }),
        }
    }

    /// Also after a panic of who had it, or the others would wait for ever for a CPU that is no more.
    pub(crate) fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `program` on every CPU to its end. The first thing that went wrong, if any.
    pub(crate) fn run(&self, program: impl Fn(On<'_>) + Sync) -> Result<(), String> {
        self.world().is_run = true;
        std::thread::scope(|scope| {
            for cpu in 0..self.turns.len() {
                let (program, on) = (&program, On { machine: self, cpu });
                scope.spawn(move || {
                    let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        drop(self.wait(cpu, self.world()));
                        program(on);
                    }));
                    let mut w = self.world();
                    if let Err(why) = end
                        && !why.is::<Stopped>()
                    {
                        w.fail("the code panicked");
                    }
                    w.cpus[cpu].done = true;
                    w.next(cpu);
                    self.wake(&w);
                });
            }
        });
        let mut w = self.world();
        for cpu in 0..self.turns.len() {
            w.drain(cpu, usize::MAX);
        }
        w.failed.take().map_or(Ok(()), Err)
    }

    fn wake(&self, w: &World) {
        if w.failed.is_some() {
            self.turns.iter().for_each(Condvar::notify_all);
        } else {
            self.turns[w.turn].notify_one();
        }
    }

    fn wait<'a>(&'a self, cpu: usize, w: MutexGuard<'a, World>) -> MutexGuard<'a, World> {
        let w = self.turns[cpu]
            .wait_while(w, |w| w.turn != cpu && w.failed.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        self.go_on(w)
    }

    fn go_on<'a>(&'a self, w: MutexGuard<'a, World>) -> MutexGuard<'a, World> {
        if let Some(why) = &w.failed {
            assert!(w.is_run, "{why}");
            self.wake(&w);
            drop(w);
            std::panic::resume_unwind(Box::new(Stopped));
        }
        w
    }
}

impl World {
    pub(crate) fn fail(&mut self, why: &str) {
        self.note(|| format!("WRONG: {why}"));
        if self.failed.is_none() {
            self.failed = Some(why.to_owned());
        }
    }

    pub(crate) fn note(&mut self, what: impl FnOnce() -> String) {
        let steps = self.steps;
        if let Some(trace) = &mut self.trace {
            if trace.len() == 1500 {
                trace.pop_front();
            }
            trace.push_back(format!("{steps:6} {}", what()));
        }
    }

    /// Chooses who runs next: anyone but `not`, where there is someone else.
    fn next(&mut self, not: usize) {
        let ready = |w: &World, cpu: usize| cpu != not && !w.cpus[cpu].done;
        let all: Vec<usize> = (0..self.cpus.len()).filter(|&n| ready(self, n)).collect();
        let awake: Vec<usize> = all
            .iter()
            .copied()
            .filter(|&n| self.cpus[n].stalled_until <= self.steps)
            .collect();
        if !awake.is_empty() {
            self.turn = self.random.pick(&awake);
        } else if self.cpus[not].done && !all.is_empty() {
            self.turn = self.random.pick(&all);
        }
    }

    /// What the hardware does by itself in a moment.
    fn hardware(&mut self) {
        let cpu = self.random.below(self.cpus.len());
        if self.random.one_in(self.rates.drain) {
            let some = 1 + self.random.below(4);
            self.drain(cpu, some);
        }
        if self.random.one_in(self.rates.speculate) {
            let va = self.guest.any_place(&mut self.random);
            if let Some(at) = self.place_of(va, va >> 63 == 0) {
                self.load_translation(cpu, at);
            }
        }
    }

    /// Lets the first `count` waiting stores of a CPU out.
    pub(crate) fn drain(&mut self, cpu: usize, count: usize) {
        for _ in 0..count {
            let next = if self.broken == Broken::StoreOrder && !self.cpus[cpu].buffer.is_empty() {
                // Not before an older store to the same place: no machine does that.
                let buffer = &self.cpus[cpu].buffer;
                let mut n = self.random.below(buffer.len());
                if let Pending::Word(word, _) = buffer[n] {
                    n = buffer
                        .iter()
                        .position(|p| matches!(p, Pending::Word(other, _) if *other == word))
                        .unwrap();
                } else {
                    n = 0;
                }
                self.cpus[cpu].buffer.remove(n)
            } else {
                self.cpus[cpu].buffer.pop_front()
            };
            match next {
                None => return,
                Some(Pending::Word(word, value)) => self.words[word] = value,
                Some(Pending::Table(at, value)) => {
                    self.tables.insert(at, value);
                    self.note(|| format!("cpu {cpu}: ARM entry {at:#x} is {value:#x} for all"));
                    self.answers();
                }
                Some(Pending::Data(what)) => self.used(cpu, &what),
                Some(Pending::Release(what)) => self.guest.release(what),
            }
        }
    }

    pub(crate) fn push(&mut self, cpu: usize, store: Pending) {
        if self.cpus[cpu].buffer.len() == STORES {
            self.drain(cpu, 1);
        }
        self.cpus[cpu].buffer.push_back(store);
    }

    /// The pages of ARM's tables that all vCPUs keep from being written.
    pub(crate) fn kept_by_all(&self) -> Vec<usize> {
        let states = &self.words[self.shape.states()..];
        let all = states.iter().take(self.shape.pages).enumerate();
        all.filter(|&(_, word)| (word & 0xff) as usize == self.shape.cpus)
            .map(|(page, _)| page)
            .collect()
    }

    /// The pages of ARM's tables that some vCPU keeps from being written.
    pub(crate) fn kept_by_some(&self) -> Vec<usize> {
        let states = &self.words[self.shape.states()..];
        let all = states.iter().take(self.shape.pages).enumerate();
        all.filter(|&(_, word)| word & 0xff != 0)
            .map(|(page, _)| page)
            .collect()
    }

    /// The entries that were ever written in a page of ARM's tables, in order: one seed is one run.
    pub(crate) fn entries_of(&self, page: usize) -> Vec<u64> {
        let all = self.tables.keys().copied();
        let mut its: Vec<_> = all
            .filter(|&at| crate::arm::page_of_tables(at) == Some(page))
            .collect();
        its.sort_unstable();
        its
    }

    /// What somebody read in a page of ARM's tables behind `word`. What was read behind the same one stays.
    pub(crate) fn note_table(&mut self, page: usize, word: u64, read: Vec<(u64, Option<u64>)>) {
        let noted = self.noted.entry(page).or_default();
        if noted.0 != word {
            *noted = (word, HashMap::new());
        }
        noted.1.extend(read);
    }

    /// How many pages of ARM's tables all vCPUs keep from being written, and how often one stopped to.
    pub(crate) fn kept(&self) -> [u64; 2] {
        let states = &self.words[self.shape.states()..];
        let all = states
            .iter()
            .filter(|&word| (word & 0xff) as usize == self.shape.cpus);
        [
            all.count() as u64,
            states.iter().map(|word| word >> 8).sum(),
        ]
    }

    /// How many vCPUs keep the page with ARM's entry at `at`.
    pub(crate) fn keepers(&self, at: u64) -> u64 {
        let page = crate::arm::page_of_tables(at).expect("it is one of a table");
        self.words[self.shape.states() + page] & 0xff
    }

    /// A word of the monitor's as `cpu` reads it.
    pub(crate) fn load(&self, cpu: usize, word: usize) -> u64 {
        let own = self.cpus[cpu].buffer.iter().rev();
        own.filter_map(|p| match p {
            Pending::Word(at, value) if *at == word => Some(*value),
            _ => None,
        })
        .next()
        .unwrap_or(self.words[word])
    }

    fn load_many(&self, cpu: usize, word: usize, words: usize) -> Vec<u64> {
        let mut all = self.words[word..word + words].to_vec();
        for p in &self.cpus[cpu].buffer {
            if let Pending::Word(at, value) = p
                && (word..word + words).contains(at)
            {
                all[at - word] = *value;
            }
        }
        all
    }

    /// Stores `values` from `word` on, in any order. Those that change nothing are left out: only
    /// the CPU itself writes there, so nobody could tell.
    fn store_many(&mut self, cpu: usize, word: usize, values: &[u64]) {
        let now = self.load_many(cpu, word, values.len());
        let mut stores: Vec<(usize, u64)> = (0..values.len())
            .filter(|&n| now[n] != values[n])
            .map(|n| (word + n, values[n]))
            .collect();
        self.random.shuffle(&mut stores);
        for (at, value) in stores {
            self.push(cpu, Pending::Word(at, value));
        }
    }

    /// Where the CPU has an ARM address, for an access with the rights of EL0 or of EL1.
    fn place_of(&self, va: u64, user: bool) -> Option<u64> {
        let Some(layout) = self.wide else {
            return Some(va);
        };
        let at = va.wrapping_add(layout.added(user));
        let bits = at.cast_signed() >> 47;
        (bits == 0 || bits == -1).then_some(at)
    }

    /// The CPU walks its tables for `va` by itself. Whether there is a translation, which the TLB has then.
    pub(crate) fn load_translation(&mut self, cpu: usize, va: u64) -> bool {
        let Some(root) = self.cpus[cpu].root else {
            return false;
        };
        let reserved = self.words[((root - WORDS_AT) / 8) as usize + RESERVED.0];
        if reserved != RESERVED.1 {
            self.fail("the tables in use have lost the monitor's own entry");
        }
        let tag = self.cpus[cpu].tag;
        let covers = |p: &&Pointer| p.va == va >> (12 + 9 * p.level) && p.tag == tag;
        let known: Vec<Pointer> = self.cpus[cpu]
            .pointers
            .iter()
            .filter(covers)
            .copied()
            .collect();
        let mut from = Pointer {
            va: 0,
            level: 4,
            table: root,
            tag,
        };
        if !known.is_empty() && !self.random.one_in(3) {
            from = self.random.pick(&known);
        }
        let (mut table, mut level) = (from.table, from.level);
        loop {
            let shift = 12 + 9 * (level - 1);
            let at = table.wrapping_sub(WORDS_AT) / 8 + (va >> shift & 511);
            let pool = self.pool(cpu);
            if !pool.contains(&(at as usize)) {
                self.note(|| format!("cpu {cpu}: a walk for {va:#x} reads a table at {table:#x}"));
                self.fail("the CPU takes for a table what is none of its tables");
                return false;
            }
            let entry = if self.forwards {
                self.load(cpu, at as usize)
            } else {
                self.words[at as usize]
            };
            if entry & 1 == 0 {
                return false;
            }
            let to = entry & 0x000f_ffff_ffff_f000;
            if level == 1 || entry >> 7 & 1 != 0 {
                let new = Entry {
                    va: va >> shift << shift,
                    bits: shift,
                    pa: to,
                    write: entry >> 1 & 1 != 0,
                    user: entry >> 2 & 1 != 0,
                    global: entry >> 8 & 1 != 0,
                    tag,
                };
                if entry >> 63 == 0 {
                    self.fail("an ARM page can be executed");
                }
                self.note(|| format!("cpu {cpu}: the TLB loads {new:x?}"));
                let slot = self.random.below(48);
                let tlb = &mut self.cpus[cpu].tlb;
                match tlb.get_mut(slot) {
                    Some(old) => *old = new,
                    None => tlb.push(new),
                }
                return true;
            }
            level -= 1;
            table = to;
            let new = Pointer {
                va: va >> (12 + 9 * level),
                level,
                table,
                tag,
            };
            let slot = self.random.below(16);
            let pointers = &mut self.cpus[cpu].pointers;
            match pointers.get_mut(slot) {
                Some(old) => *old = new,
                None => pointers.push(new),
            }
        }
    }

    /// The physical address of a CPU's first frame.
    pub(crate) fn frames_at(&self, cpu: usize) -> u64 {
        WORDS_AT + self.shape.pool(cpu) as u64 * 8
    }

    /// The words of a CPU's own frames.
    fn pool(&self, cpu: usize) -> std::ops::Range<usize> {
        let start = self.shape.pool(cpu);
        start..start + self.shape.frames * 512
    }

    /// The translation of `va` that a load or store takes, or `None` for a page fault. `user`: from
    /// ring 3. `ac`: ring 0 may touch what ring 3 may.
    pub(crate) fn translate(
        &mut self,
        cpu: usize,
        va: u64,
        write: bool,
        user: bool,
        ac: bool,
    ) -> Option<u64> {
        self.change_top(cpu, user);
        // Units open the pages of programs for nothing else.
        let va = self.place_of(va, user || ac && va >> 63 == 0)?;
        if self.random.one_in(self.rates.speculate) {
            self.load_translation(cpu, va);
        }
        let find = |c: &Cpu| -> Vec<Entry> {
            let here = |e: &&Entry| e.va == va >> e.bits << e.bits && (e.global || e.tag == c.tag);
            c.tlb.iter().filter(here).copied().collect()
        };
        let mut found = find(&self.cpus[cpu]);
        if found.is_empty() && self.load_translation(cpu, va) {
            found = find(&self.cpus[cpu]);
        }
        if found.is_empty() {
            return None;
        }
        let e = self.random.pick(&found);
        let allowed = if user { e.user } else { ac || !e.user };
        (allowed && (e.write || !write)).then_some(e.pa | va & ((1 << e.bits) - 1))
    }

    /// On the way into code of EL0 or of EL1: the CPU uses the top table for that level, if EL0 has its own.
    fn change_top(&mut self, cpu: usize, user: bool) {
        let c = &self.cpus[cpu];
        let Some((root, tag)) = c.tops[usize::from(user)] else {
            return;
        };
        if c.is_users == user {
            return;
        }
        self.barrier(cpu);
        let tags = self.tags;
        let c = &mut self.cpus[cpu];
        let keep = !core::mem::take(&mut c.stale[usize::from(user)]);
        (c.root, c.tag, c.is_users) = (Some(root), if tags { tag } else { 0 }, user);
        if !(tags && keep) {
            c.tlb.retain(|e| e.global || e.tag != c.tag);
            c.pointers.retain(|p| p.tag != c.tag);
        }
    }

    /// Something is forgotten with the top table in use.
    fn is_stale(&mut self, cpu: usize) {
        if self.broken != Broken::Tops {
            let c = &mut self.cpus[cpu];
            c.stale[usize::from(!c.is_users)] = true;
        }
    }

    fn barrier(&mut self, cpu: usize) {
        self.drain(cpu, usize::MAX);
    }
}

impl<'a> On<'a> {
    /// A moment passes; others may run. Then the CPU does its next thing with the world.
    pub(crate) fn step(&self) -> MutexGuard<'a, World> {
        self.moment(false)
    }

    /// The same for what only the monitor does.
    fn own_step(&self) -> MutexGuard<'a, World> {
        let mut w = self.step();
        w.cpus[self.cpu].inside = true;
        w
    }

    fn moment(&self, waiting: bool) -> MutexGuard<'a, World> {
        let (machine, cpu) = (self.machine, self.cpu);
        let mut w = machine.go_on(machine.world());
        let rates = w.rates;
        w.steps += 1;
        if w.steps > LIMIT {
            let at: Vec<(u32, bool)> = w.cpus.iter().map(|c| (c.waits_at, c.done)).collect();
            w.fail(&format!(
                "limit of steps reached, at {LIMIT}: waits at line, done: {at:?}"
            ));
        }
        w.hardware();
        let is_slow = w.cpus[cpu].is_slow && w.random.one_in(4);
        if is_slow || w.random.one_in(rates.stall) {
            w.cpus[cpu].stalled_until = w.steps + w.random.below(2000) as u64;
        }
        let stalled = w.cpus[cpu].stalled_until > w.steps;
        if waiting || stalled || w.random.one_in(rates.switch) {
            w.next(cpu);
            if w.turn != cpu {
                if !waiting && w.random.one_in(rates.hold) {
                    w.cpus[cpu].stalled_until = w.steps + w.random.below(80) as u64;
                }
                machine.wake(&w);
                return machine.wait(cpu, w);
            }
        }
        machine.go_on(w)
    }

    /// The host takes its CPU away, or gives it one.
    pub(crate) fn goes_off(&self, is_off: bool) {
        self.machine.world().cpus[self.cpu].held = is_off;
    }

    /// Whether an interrupt arrives now, between two ARM instructions.
    pub(crate) fn interrupted(&self) -> bool {
        self.machine.world().cpus[self.cpu].held = true;
        let mut w = self.step();
        w.cpus[self.cpu].held = false;
        w.cpus[self.cpu].inside = false;
        let known = core::mem::take(&mut w.cpus[self.cpu].known);
        let rate = w.rates.interrupt;
        let now = w.cpus[self.cpu].interrupt && (known || w.random.one_in(rate));
        if now {
            w.cpus[self.cpu].interrupt = false;
            w.cpus[self.cpu].quiet += 1;
        }
        now
    }
}

impl Tables for On<'_> {
    fn read(&self, at: u64) -> Option<u64> {
        let mut w = self.own_step();
        w.reads += 1;
        let own = w.cpus[self.cpu].buffer.iter().rev();
        let waiting = own
            .filter_map(|p| match p {
                Pending::Table(to, value) if *to == at => Some(*value),
                _ => None,
            })
            .next();
        waiting.or_else(|| crate::arm::read(&w.tables, at))
    }
}

impl Hardware for On<'_> {
    fn load(&self, word: usize) -> u64 {
        self.own_step().load(self.cpu, word)
    }

    fn store(&self, word: usize, value: u64) {
        let mut w = self.own_step();
        w.note(|| format!("cpu {}: word {word:#x} = {value:#x}", self.cpu));
        w.push(self.cpu, Pending::Word(word, value));
    }

    fn clear(&self, word: usize, words: usize) {
        let mut w = self.own_step();
        w.note(|| format!("cpu {}: words {word:#x} + {words:#x} = 0", self.cpu));
        w.store_many(self.cpu, word, &vec![0; words]);
    }

    fn copy(&self, from: usize, to: usize, words: usize) {
        let mut w = self.own_step();
        let values = w.load_many(self.cpu, from, words);
        w.store_many(self.cpu, to, &values);
    }

    fn add(&self, word: usize, value: u64) -> u64 {
        let mut w = self.own_step();
        w.barrier(self.cpu);
        let old = w.words[word];
        w.note(|| format!("cpu {}: word {word:#x} was {old:#x}, + {value}", self.cpu));
        w.words[word] += value;
        old
    }

    fn fence(&self) {
        let mut w = self.own_step();
        if w.broken != Broken::Fence {
            w.barrier(self.cpu);
        }
    }

    fn gives_up_high(&self) {
        self.own_step().given_up += 1;
    }

    fn frame(&self, word: usize) -> u64 {
        assert!(word.is_multiple_of(512));
        WORDS_AT + word as u64 * 8
    }

    fn forget(&self, va: u64) {
        let mut w = self.own_step();
        w.note(|| format!("cpu {}: forget {va:#x}", self.cpu));
        w.barrier(self.cpu);
        let Some(va) = w.place_of(va, va >> 63 == 0) else {
            return;
        };
        w.is_stale(self.cpu);
        if w.broken != Broken::Forget {
            let c = &mut w.cpus[self.cpu];
            c.tlb
                .retain(|e| e.va != va >> e.bits << e.bits || !e.global && e.tag != c.tag);
            c.pointers.retain(|p| p.tag != c.tag);
        }
    }

    fn forget_space(&self) {
        let mut w = self.own_step();
        w.note(|| format!("cpu {}: forget_space", self.cpu));
        w.is_stale(self.cpu);
        w.barrier(self.cpu);
        if w.broken != Broken::ForgetSpace {
            let c = &mut w.cpus[self.cpu];
            c.tlb.retain(|e| e.global || e.tag != c.tag);
            c.pointers.retain(|p| p.tag != c.tag);
        }
    }

    fn forget_all(&self) {
        let mut w = self.own_step();
        w.note(|| format!("cpu {}: forget_all", self.cpu));
        w.barrier(self.cpu);
        if w.broken != Broken::ForgetAll {
            w.cpus[self.cpu].tlb.clear();
            w.cpus[self.cpu].pointers.clear();
        }
    }

    fn use_tables(&self, root: u64, tag: u16, keep: bool) {
        let mut w = self.own_step();
        w.barrier(self.cpu);
        let (tags, broken) = (w.tags, w.broken);
        w.note(|| {
            format!(
                "cpu {}: tables at {root:#x}, tag {tag}, keep {keep}",
                self.cpu
            )
        });
        let c = &mut w.cpus[self.cpu];
        c.root = Some(root);
        c.tag = if tags { tag } else { 0 };
        (c.tops, c.is_users) = ([Some((root, tag)), None], false);
        if !(tags && keep) && broken != Broken::Keep {
            c.tlb.retain(|e| e.global || e.tag != c.tag);
            c.pointers.retain(|p| p.tag != c.tag);
        }
    }

    fn use_for_users(&self, top: Option<(u64, u16)>) {
        let mut w = self.own_step();
        w.note(|| format!("cpu {}: top and tag {top:x?} for EL0", self.cpu));
        let c = &mut w.cpus[self.cpu];
        c.tops[1] = top;
        c.stale = [false, true];
    }

    fn request(&self, cpus: u64) {
        for cpu in (0..64).filter(|cpu| cpus >> cpu & 1 != 0) {
            let mut w = self.own_step();
            if w.broken != Broken::Request {
                w.guest.counts.requests += 1;
                w.note(|| format!("cpu {} asks cpu {cpu}", self.cpu));
                w.cpus[cpu].interrupt = true;
            }
        }
    }

    #[track_caller]
    fn pause(&self) {
        let line = std::panic::Location::caller().line();
        self.moment(true).cpus[self.cpu].waits_at = line;
    }

    fn is_held(&self, cpu: usize, _: u32) -> bool {
        let mut w = self.own_step();
        if w.broken == Broken::Held {
            return true;
        }
        let held = (w.cpus[cpu].held || w.cpus[cpu].inside) && w.cpus[cpu].interrupt;
        if held {
            // The host's switch to another program is a barrier.
            w.barrier(cpu);
            w.cpus[cpu].known = true;
            w.guest.counts.held += 1;
        }
        held
    }

    fn guest_physical(&self, pa: u64) -> u64 {
        pa + crate::arm::MEMORY_MOVED
    }

    fn is_memory(&self, pa: u64) -> bool {
        pa < crate::arm::MEMORY_ENDS
    }

    fn page(&self, at: u64) -> Option<usize> {
        crate::arm::page_of_tables(at.wrapping_sub(crate::arm::MEMORY_MOVED))
    }

    fn address(&self, page: usize) -> u64 {
        crate::arm::TABLES_AT + ((page as u64) << 12)
    }

    fn is_plain(&self, pa: u64, len: u64) -> bool {
        crate::arm::is_plain(pa, len)
    }
}
