//! A model of docs/interfaces/page-marks.md, section 12, also of what has no code yet: marks, `life`, `changes`, doubt, sets that
//! are given to another space, numbers that are given again, and runs of pages with one mark.
//!
//! Each vCPU is a task that stops at every load and store of what others may see. A store lies in the vCPU's own buffer
//! first, as on x86, and gets to memory after so many steps, or at the next full barrier. What the vCPUs run is held to
//! [`tlb`](super::tlb), by the rule that section 12 has: only what this vCPU's own TLB could have.
//!
//! Each step that a history needs has a name in [`World::with`], and [`histories`] leaves it out in turn.
use core::cell::{Cell, RefCell};
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use std::boxed::Box;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::string::String;
use std::vec::Vec;

use super::tlb::{Cpus, Drop, PAGE, PAGES, PART, Program};

mod histories;

/// Numbers of pages, sets that each vCPU has, words of a page, and memory for units.
const NUMBERS: usize = 6;
const SETS: usize = 2;
const WORDS: usize = 2;
const UNITS: usize = 9;
/// Runs of pages: one for each page alone, by its number, and then one for each table of the last level.
const RUNS: usize = NUMBERS + PLACES / PAGES as usize;
/// So many entries a run's log keeps, and so often it names a page that stays in the run.
const RING: u64 = 4;
const NAMED: u64 = 4;
/// Frames that hold code, and the pages of addresses.
const FRAMES: usize = 16;
const PLACES: usize = 8;
const FIRST_FRAME: u64 = 0x300_0000;
const AWAY: u64 = u64::MAX;

/// What a vCPU is to do next. Places are pages of addresses, by their number.
#[derive(Clone, Copy, Debug)]
enum Do {
    /// Runs the word there.
    Run(usize, usize),
    /// The same, and leaves on the return stack where it was.
    Call(usize, usize),
    Ret,
    Write(u64, u64),
    /// Writes a word of a frame.
    Code(usize, usize, u8),
    Tlbi(Drop, bool),
    Dsb,
    Program(Program),
    /// Stops for a while, as at a `wfi`: none of its sets is in use.
    Sleep,
    /// Drops the page with this number for room.
    Room(usize),
    Tell,
    Await(usize),
}

#[derive(Clone, Debug)]
struct History {
    words: BTreeMap<u64, u64>,
    cpus: Vec<(Program, Vec<Do>)>,
    /// Pages of one table have one mark (12.12). Else each has its own.
    runs: bool,
}

/// What others may read or write.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum At {
    /// An entry of ARM's tables.
    Arm(u64),
    /// A word of a frame.
    Word(usize, usize),
    Mark(usize, usize, usize),
    /// A program's number, or 0: whose set it is.
    Whose(usize, usize),
    Doubt(usize, usize),
    /// A set's number and one, or 0 while the vCPU sleeps.
    InUse(usize),
    Life(usize),
    /// A change and one.
    GoodFor(usize),
    Place(usize),
    /// The ARM address in a page's gates.
    GatePc(usize),
    /// The run that a page is in, and whether it is about to leave it.
    Run(usize),
    Loose(usize),
    /// Once this has passed, whoever has the mark of the page's run has walked to the page too.
    Fresh(usize),
    /// How often its run's log has named a page.
    Named(usize),
    /// A run's log: its pages, and how many there have ever been.
    Log(usize, u64),
    Head(usize),
    /// Whether some page of a run is global.
    Global(usize),
    Starts(usize),
    Left(usize),
    Leaving(usize),
    Lock(usize),
    Changes(usize),
    ByFrame(usize),
    ByAddress(usize),
    Now,
    Seen(usize),
    Asked(usize),
    /// How many `TLBI`s for all vCPUs there were.
    Tlbis,
    Told,
    /// A vCPU's lookup table: the entry of a place and a word.
    Entry(usize, usize, usize),
    /// A unit's straight link to a word of its page.
    Straight(usize, usize),
    /// A unit's exit to the same word of the next place: the gate it leads to, and the page whose list has it, and one.
    Link(usize),
    To(usize),
}

/// So many vCPUs a history may have.
const CPUS: usize = 4;
/// So many places there are for each kind of [`At`], and kinds.
const KIND: usize = 128;
const KINDS: usize = 32;

impl At {
    fn index(self) -> usize {
        let (kind, at) = match self {
            At::Arm(at) => {
                // First tables and those of the last level, 8 of each, with 4 entries here.
                let last = usize::from(at >= 0x200_0000);
                (0, last * 64 + (at / PAGE % 8 * 8 + at % PAGE / 8) as usize)
            }
            At::Word(frame, word) => (1, frame * WORDS + word),
            At::Mark(cpu, set, run) => (2, (cpu * SETS + set) * RUNS + run),
            At::Whose(cpu, set) => (3, cpu * SETS + set),
            At::Doubt(cpu, set) => (4, cpu * SETS + set),
            At::InUse(cpu) => (5, cpu),
            At::Life(page) => (6, page),
            At::GoodFor(page) => (7, page),
            At::Place(page) => (8, page),
            At::GatePc(page) => (9, page),
            At::Starts(page) => (10, page),
            At::Left(page) => (11, page),
            At::Leaving(page) => (12, page),
            At::Lock(page) => (13, page),
            At::Changes(frame) => (14, frame),
            At::ByFrame(frame) => (15, frame),
            At::ByAddress(place) => (16, place),
            At::Now => (17, 0),
            At::Told => (17, 1),
            At::Seen(cpu) => (18, cpu),
            At::Asked(cpu) => (19, cpu),
            At::Tlbis => (24, 0),
            At::Run(page) => (25, page),
            At::Loose(page) => (26, page),
            At::Fresh(page) => (27, page),
            At::Named(page) => (28, page),
            At::Log(run, at) => (29, run * RING as usize + (at % RING) as usize),
            At::Head(run) => (30, run),
            At::Global(run) => (31, run),
            At::Entry(cpu, place, word) => (20, (cpu * PLACES + place) * WORDS + word),
            At::Straight(unit, word) => (21, unit * WORDS + word),
            At::Link(unit) => (22, unit),
            At::To(unit) => (23, unit),
        };
        debug_assert!(at < KIND, "{self:?} has a place");
        kind * KIND + at
    }
}

struct Memory {
    now: Vec<u64>,
    /// Each vCPU's stores that nobody else sees yet, and the step from which on they may.
    late: Vec<VecDeque<(u64, At, u64)>>,
}

#[derive(Clone, Copy, Debug)]
struct Unit {
    page: usize,
    place: usize,
    word: usize,
    says: u8,
}

/// What is under a page's lock, or under one that everything here has for a single step.
struct Rest {
    units: Vec<Option<Unit>>,
    /// The exits that lead to each page.
    lists: Vec<BTreeSet<usize>>,
    /// Links that a move cut, at the page of their other end.
    hints: Vec<Vec<Hint>>,
    /// Whether the number is given to a page.
    numbers: Vec<bool>,
    /// What is to be done once a moment has passed.
    later: VecDeque<(u64, Then)>,
    /// Pages that nothing leads to, for other places: since when, the page, and where it is in the indexes.
    parked: Vec<(u64, usize, (usize, usize))>,
}

/// The exit of a unit led from one page to the same word of another. Any of this may be somebody else's by now.
#[derive(Clone, Copy, Debug)]
struct Hint {
    exit: usize,
    from: usize,
    to: usize,
}

#[derive(Clone, Copy, Debug)]
enum Then {
    Unit(usize),
    /// This page goes out of the indexes, where it was for a frame and a place.
    Number(usize, usize, usize),
}

struct World {
    memory: RefCell<Memory>,
    rest: RefCell<Rest>,
    arm: RefCell<Cpus>,
    /// For each frame, what each of its versions said.
    said: RefCell<Vec<Vec<[u8; WORDS]>>>,
    programs: Vec<Program>,
    steps: Cell<u64>,
    random: Cell<u64>,
    waits: Cell<bool>,
    /// The one that runs is to stand still after so many steps of its own.
    naps: Vec<Cell<Option<u64>>>,
    cpus: usize,
    runs: bool,
    without: &'static str,
}

struct Tick(bool);

impl Future for Tick {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        if core::mem::replace(&mut self.0, true) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl World {
    fn below(&self, n: u64) -> u64 {
        let mut x = self.random.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.random.set(x);
        (x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) % n
    }

    /// Whether this step is taken, or left out to see that the model finds that.
    fn with(&self, step: &str) -> bool {
        self.without != step
    }

    fn drain(&self, cpu: usize) {
        self.drain_until(cpu, u64::MAX);
    }

    fn drain_due(&self) {
        for cpu in 0..self.cpus {
            self.drain_until(cpu, self.steps.get());
        }
    }

    fn drain_until(&self, cpu: usize, step: u64) {
        let memory = &mut *self.memory.borrow_mut();
        while let Some((_, at, what)) = memory.late[cpu].pop_front_if(|first| first.0 <= step) {
            memory.now[at.index()] = what;
            // Of two vCPUs' writes to one place the later one is that which gets to memory later.
            match at {
                At::Arm(at) => self.arm.borrow_mut().write(cpu, at, what),
                At::Word(frame, _) => {
                    let word = |word| memory.now[At::Word(frame, word).index()] as u8;
                    self.writes_code(cpu, frame, [word(0), word(1)]);
                }
                _ => {}
            }
        }
    }

    fn writes_code(&self, cpu: usize, frame: usize, says: [u8; WORDS]) {
        let at = FIRST_FRAME + frame as u64 * PAGE;
        self.arm.borrow_mut().write_code(cpu, at);
        self.said.borrow_mut()[frame].push(says);
    }
}

/// A vCPU, and what it alone knows.
struct Vcpu<'a> {
    world: &'a World,
    me: usize,
    now: Program,
    set: usize,
    /// The unit it is in.
    here: Option<usize>,
    /// The return stack: the ARM address, and the unit as long as that is good.
    returns: Vec<((usize, usize), Option<usize>)>,
    /// The moment that its next `dsb` waits for.
    queued: u64,
    /// How often it has been quiet.
    quiets: u64,
    /// When each set was last used.
    used: [u64; SETS],
    switches: u64,
    /// How far each set has read the logs of the runs. `None`: it looks at each page of the run.
    read: [[Option<u64>; RUNS]; SETS],
}

const fn place_of(frame: usize, place: usize) -> u64 {
    (frame as u64) << 32 | place as u64 | 1 << 63
}

const fn of_place(place: u64) -> (usize, usize) {
    ((place >> 32) as usize & 0xffff, place as usize & 0xffff)
}

/// An entry's gate: the page, the unit, and the run whose mark it tests.
const fn gate(page: usize, unit: usize, run: usize) -> u64 {
    place_of(page, unit) | (run as u64) << 48
}

/// The entry itself.
const STRAIGHT: u64 = 1 << 56;

const fn run_of(gate: u64) -> usize {
    (gate >> 48) as usize & 0xf
}

fn leads(to: u64, page: usize, unit: usize) -> bool {
    to != 0 && of_place(to) == (page, unit)
}

/// What stands in the way of a run's mark.
enum Unread {
    /// This page is not for who asks, or is named too often.
    Leaves(usize),
    /// The code in this one, with this `life`, may be old.
    Old(usize, u64),
    /// Something changed meanwhile.
    Again,
}

const fn frame_at(at: u64) -> usize {
    ((at - FIRST_FRAME) / PAGE) as usize
}

const fn address(place: usize) -> u64 {
    let place = place as u64;
    place / PAGES * PART + place % PAGES * PAGE
}

/// The units of a page's words, in one store.
fn starts(all: [Option<usize>; WORDS]) -> u64 {
    let one = |unit: Option<usize>| unit.map_or(0, |unit| unit as u64 + 1);
    one(all[0]) | one(all[1]) << 32
}

const fn start(all: u64, word: usize) -> Option<usize> {
    ((all >> (32 * word)) as usize & 0xffff).checked_sub(1)
}

const fn numbers(all: u64) -> impl Iterator<Item = usize> {
    struct Bits(u64);
    impl Iterator for Bits {
        type Item = usize;
        fn next(&mut self) -> Option<usize> {
            let first = (self.0 != 0).then(|| self.0.trailing_zeros() as usize)?;
            self.0 &= self.0 - 1;
            Some(first)
        }
    }
    Bits(all)
}

/// A frame, and whether for all ASIDs.
type Walked = Option<(usize, bool)>;

impl Vcpu<'_> {
    async fn step(&self) {
        Tick(false).await;
    }

    async fn load(&self, at: At) -> u64 {
        self.step().await;
        let memory = self.world.memory.borrow();
        let own = memory.late[self.me].iter().rev().find(|late| late.1 == at);
        own.map_or_else(|| memory.now[at.index()], |own| own.2)
    }

    async fn store(&self, at: At, what: u64) {
        self.step().await;
        let world = self.world;
        let wait = [0, 0, 2, 10, 40, 300][world.below(6) as usize];
        let due = world.steps.get() + wait;
        world.memory.borrow_mut().late[self.me].push_back((due, at, what));
        world.drain_due();
    }

    /// A locked instruction. Returns what was there.
    async fn change(&self, at: At, to: impl Fn(u64) -> u64) -> u64 {
        self.step().await;
        self.world.drain(self.me);
        let mut memory = self.world.memory.borrow_mut();
        let cell = &mut memory.now[at.index()];
        let before = *cell;
        *cell = to(before);
        before
    }

    /// A full barrier, by the name of its place.
    async fn barrier(&self, name: &str) {
        self.step().await;
        if self.world.with(name) {
            self.world.drain(self.me);
        } else {
            // What the barrier is for: what it has stored stays with it, it goes on for a few steps, and then others do.
            let world = self.world;
            if world.below(2) == 0 {
                let late = [40, 300, 1000][world.below(3) as usize];
                for store in &mut world.memory.borrow_mut().late[self.me] {
                    store.0 += late;
                }
                world.naps[self.me].set(Some(world.below(6)));
            }
        }
    }

    /// Others are to do something first.
    async fn pause(&self) {
        self.world.drain(self.me);
        self.world.waits.set(true);
        self.step().await;
    }

    async fn lock(&self, page: usize) {
        while self.change(At::Lock(page), |_| 1).await != 0 {
            self.pause().await;
        }
    }

    async fn unlock(&self, page: usize) {
        self.store(At::Lock(page), 0).await;
    }

    /// The moment after now.
    async fn next(&self) -> u64 {
        self.change(At::Now, |now| now + 1).await + 1
    }

    /// Lets go of all host addresses.
    fn let_go(&mut self) {
        self.here = None;
        self.returns.iter_mut().for_each(|at| at.1 = None);
    }

    async fn quiet(&mut self) {
        self.let_go();
        self.quiets += 1;
        let now = self.load(At::Now).await;
        self.store(At::Seen(self.me), now).await;
        self.barrier("behind quiet").await;
    }

    /// Out of translated code for a while, and back.
    async fn quiet_and_look(&mut self) {
        self.quiet().await;
        self.look_if_in_doubt().await;
    }

    async fn passed(&self, moment: u64) -> bool {
        self.barrier("before seen").await;
        for cpu in 0..self.world.cpus {
            if self.load(At::Seen(cpu)).await < moment {
                return false;
            }
        }
        true
    }

    /// Does what has waited for a moment.
    async fn settle(&self) {
        let first = self.world.rest.borrow().later.front().copied();
        let Some((moment, _)) = first else { return };
        if !self.passed(moment).await {
            return;
        }
        let next = |rest: &mut Rest| rest.later.pop_front_if(|later| later.0 <= moment);
        let Some((_, then)) = next(&mut self.world.rest.borrow_mut()) else {
            return;
        };
        match then {
            Then::Unit(unit) => self.world.rest.borrow_mut().units[unit] = None,
            Then::Number(page, frame, place) => {
                let bit = 1 << page;
                self.change(At::ByFrame(frame), |all| all & !bit).await;
                self.change(At::ByAddress(place), |all| all & !bit).await;
                self.world.rest.borrow_mut().numbers[page] = false;
            }
        }
    }

    async fn walk(&self, place: usize) -> Walked {
        self.walk_as(self.now, place).await
    }

    async fn walk_as(&self, program: Program, place: usize) -> Walked {
        loop {
            let begun = self.load(At::Tlbis).await;
            let table = self.table(program, place).await;
            let found = self.entry(table, place).await;
            if self.counts(begun).await {
                return found;
            }
        }
    }

    /// Whether what this vCPU has read of ARM's tables counts, as no `TLBI` came since there were so many. Nobody waits for a
    /// walk, so a table on its way may be something else by now.
    async fn counts(&self, begun: u64) -> bool {
        self.load(At::Tlbis).await == begun || !self.world.with("looks whether a TLBI came")
    }

    /// The table of the last level.
    async fn table(&self, program: Program, place: usize) -> Option<u64> {
        let at = address(place);
        let table = self.load(At::Arm(program.1 + at / PART * 8)).await;
        (table & 3 == 3).then_some(table & 0xffff_ffff_c000)
    }

    async fn entry(&self, table: Option<u64>, place: usize) -> Walked {
        let at = table? + address(place) % PART / PAGE * 8;
        let entry = self.load(At::Arm(at)).await;
        let found = || (frame_at(entry & 0xffff_ffff_c000), entry & 1 << 11 == 0);
        (entry & 3 == 3).then(found)
    }

    fn program(&self, whose: u64) -> Option<Program> {
        let number = (whose as usize).checked_sub(1)?;
        Some(self.world.programs[number])
    }

    // 12.3

    /// Takes the run's marks in the sets that `whose` says yes to: the vCPU, the set, its ASID, and the mark. Returns
    /// what a `dsb` that depends on it is to wait for.
    async fn take(
        &mut self,
        run: usize,
        whose: impl Fn(usize, usize, Option<u16>, u64) -> bool,
    ) -> u64 {
        if self.world.with("leaving") {
            self.change(At::Leaving(run), |n| n + 1).await;
        }
        let mut had = Vec::new();
        for cpu in 0..self.world.cpus {
            for set in 0..SETS {
                let of = self.load(At::Whose(cpu, set)).await;
                let of = self.program(of).map(|of| of.0);
                let mark = self.load(At::Mark(cpu, set, run)).await;
                if mark != 0 && whose(cpu, set, of, mark) {
                    self.store(At::Mark(cpu, set, run), 0).await;
                    had.push((cpu, set));
                }
            }
        }
        self.barrier("behind the marks").await;
        let mut is_used = false;
        for &(cpu, set) in &had {
            is_used |= self.load(At::InUse(cpu)).await == set as u64 + 1;
        }
        let mut moment = 0;
        if is_used {
            moment = self.next().await;
            if self.world.with("left is never lowered") {
                self.change(At::Left(run), |left| left.max(moment)).await;
            } else {
                self.store(At::Left(run), moment).await;
            }
        }
        if self.world.with("leaving") {
            self.change(At::Leaving(run), |n| n - 1).await;
        }
        if had.contains(&(self.me, self.set)) && self.world.with("who takes its own lets go") {
            self.let_go();
        }
        if !self.world.with("asks who else has taken") {
            return moment;
        }
        if self.load(At::Leaving(run)).await != 0 {
            return self.next().await;
        }
        self.load(At::Left(run)).await
    }

    async fn take_own(&mut self, run: usize) {
        let own = (self.me, self.set);
        self.take(run, |cpu, set, _, _| (cpu, set) == own).await;
    }

    // 12.4

    /// Finds the unit of a word. `None`: ARM's fault.
    async fn ask(&mut self, place: usize, word: usize) -> Option<(usize, usize)> {
        for _ in 0..300 {
            let begun = self.load(At::Tlbis).await;
            let table = self.table(self.now, place).await;
            let Some((frame, global)) = self.entry(table, place).await else {
                self.walk(place).await?;
                continue;
            };
            let Some((page, life)) = self.find(frame, place).await else {
                self.new_page(frame, place).await;
                continue;
            };
            let its = place_of(frame, place);
            if life % 2 == 1 {
                self.pause().await;
                continue;
            }
            let changes = self.load(At::Changes(frame)).await;
            if self.load(At::GoodFor(page)).await != changes + 1 {
                self.compare(page, life).await;
                continue;
            }
            let run = self.load(At::Run(page)).await as usize;
            // Others have the run's mark still who have not walked to a page that is just coming.
            let comes = run >= NUMBERS && self.load(At::Fresh(page)).await == AWAY;
            if comes && self.world.with("nobody before who brings it") {
                self.pause().await;
                continue;
            }
            let read = self.reads_log(run, table, page).await;
            if !self.counts(begun).await {
                continue;
            }
            let head = match read {
                Ok(head) => head,
                Err(Unread::Leaves(page)) => {
                    self.leave(page, run).await;
                    continue;
                }
                Err(Unread::Old(page, life)) => {
                    self.compare(page, life).await;
                    continue;
                }
                Err(Unread::Again) => {
                    self.pause().await;
                    continue;
                }
            };
            if global {
                self.store(At::Global(run), 1).await;
            }
            let is_global = if self.world.with("global stays with the run") {
                self.load(At::Global(run)).await != 0
            } else {
                global
            };
            let mark = if is_global { 2 } else { 1 };
            self.store(At::Mark(self.me, self.set, run), mark).await;
            self.barrier("behind a mark").await;
            let walks =
                !self.world.with("walks again") || self.walk(place).await == Some((frame, global));
            let lives = !self.world.with("life again")
                || self.load(At::Life(page)).await == life
                    && (self.load(At::Place(page)).await == its
                        || !self.world.with("the place it wants"));
            let is_good =
                !self.world.with("changes again") || self.load(At::Changes(frame)).await == changes;
            let is_read =
                !self.world.with("the log again") || self.load(At::Head(run)).await == head;
            if !(walks && lives && is_good && is_read) {
                self.take_own(run).await;
                continue;
            }
            self.read[self.set][run] = Some(head);
            let quiets = self.quiets;
            if start(self.load(At::Starts(page)).await, word).is_none() {
                self.translate(page, word).await;
            }
            let Some(unit) = start(self.load(At::Starts(page)).await, word) else {
                continue;
            };
            let entry = At::Entry(self.me, place, word);
            self.store(entry, gate(page, unit, run)).await;
            self.barrier("behind an entry").await;
            let lives = self.load(At::Life(page)).await == life;
            let stands = start(self.load(At::Starts(page)).await, word) == Some(unit);
            if self.world.with("starts again") && !(lives && stands)
                || self.world.with("an entry's run again") && !self.is_in(page, run).await
            {
                self.store(entry, 0).await;
                continue;
            }
            if self.quiets != quiets && self.world.with("was quiet since") {
                let mark = self.load(At::Mark(self.me, self.set, run)).await;
                if mark == 0 || self.load(At::Doubt(self.me, self.set)).await != 0 {
                    continue;
                }
            }
            return Some((page, unit));
        }
        panic!("vCPU {} asks for ever", self.me);
    }

    /// Whether a page is in this run and stays there. In this order, as it says that it goes first, and takes that back
    /// last.
    async fn is_in(&self, page: usize, run: usize) -> bool {
        self.load(At::Loose(page)).await == 0 && self.load(At::Run(page)).await == run as u64
    }

    // 12.12

    /// Looks at each page of the run that this set hasn't walked to, but the one that is asked for. Returns how far the
    /// log went before.
    async fn reads_log(&self, run: usize, table: Option<u64>, asked: usize) -> Result<u64, Unread> {
        let head = self.load(At::Head(run)).await;
        if run < NUMBERS {
            return Ok(head);
        }
        let mut pages: Vec<usize> = (0..NUMBERS).collect();
        if let Some(read) = self.read[self.set][run]
            && head - read
                < if self.world.with("the ring is one short") {
                    RING
                } else {
                    RING + 1
                }
            && self.world.with("reads the log")
        {
            // What is written over these meanwhile comes behind a later end, which is seen at the look behind the mark.
            // So the ring is one short: another page may be in the middle of being written at this end.
            let mut named = Vec::new();
            for at in read..head {
                named.push(self.load(At::Log(run, at)).await as usize);
            }
            pages = named;
        } else if !self.world.with("reads the log") {
            pages.clear();
        }
        for page in pages {
            let life = self.load(At::Life(page)).await;
            if life % 2 == 1 || self.load(At::Run(page)).await != run as u64 {
                continue;
            }
            if self.load(At::Named(page)).await >= NAMED {
                return Err(Unread::Leaves(page));
            }
            if page == asked {
                continue;
            }
            let (frame, place) = of_place(self.load(At::Place(page)).await);
            let walked = self.entry(table, place).await;
            let changes = self.load(At::Changes(frame)).await;
            let is_good = self.load(At::GoodFor(page)).await == changes + 1;
            if self.load(At::Life(page)).await != life {
                return Err(Unread::Again);
            }
            match walked {
                Some((its, global)) if its == frame => {
                    if global {
                        self.store(At::Global(run), 1).await;
                    }
                }
                _ => return Err(Unread::Leaves(page)),
            }
            if !is_good {
                return Err(Unread::Old(page, life));
            }
        }
        Ok(head)
    }

    /// Somebody has to look at the page again.
    async fn log(&self, run: usize, page: usize) {
        if run < NUMBERS {
            return;
        }
        let lock = NUMBERS + run;
        self.lock(lock).await;
        let head = self.load(At::Head(run)).await;
        self.store(At::Log(run, head), page as u64).await;
        self.store(At::Head(run), head + 1).await;
        self.unlock(lock).await;
    }

    /// The page gets a run of its own.
    async fn leave(&mut self, page: usize, run: usize) {
        self.lock(page).await;
        let life = self.load(At::Life(page)).await;
        if life % 2 == 1 || run < NUMBERS || !self.is_in(page, run).await {
            return self.unlock(page).await;
        }
        if !self.world.with("the number last") {
            self.store(At::Run(page), page as u64).await;
        }
        if self.world.with("says that it leaves") {
            self.store(At::Loose(page), 1).await;
        }
        self.barrier("behind loose").await;
        let all = self.load(At::Starts(page)).await;
        let units: Vec<usize> = (0..WORDS).filter_map(|word| start(all, word)).collect();
        if self.world.with("the ways in are cut") {
            for &unit in &units {
                self.cut_from_outside(page, unit, false).await;
            }
        }
        self.unlock(page).await;
        if self.world.with("the ways out are cut") {
            self.cut_exits(&units, false).await;
        }
        self.barrier("before it has left").await;
        if self.world.with("a moment as it leaves") {
            let moment = self.next().await;
            self.change(At::Left(page), |left| left.max(moment)).await;
        }
        self.store(At::Global(page), 0).await;
        self.store(At::Run(page), page as u64).await;
        self.store(At::Loose(page), 0).await;
    }

    /// The page has come to a run, at this place. Who brings it may have the mark already.
    async fn comes(&mut self, page: usize, run: usize, (frame, place): (usize, usize)) {
        if run < NUMBERS {
            return;
        }
        let changes = self.load(At::GoodFor(page)).await;
        self.log(run, page).await;
        let own = (self.me, self.set);
        if self.world.with("others' marks as it comes") {
            self.take(run, |cpu, set, _, _| (cpu, set) != own).await;
        }
        let moment = self.next().await;
        self.store(At::Fresh(page), moment).await;
        self.barrier("behind a page that comes").await;
        let walked = self.walk(place).await.map(|walked| walked.0);
        let is_good = changes == 0 || self.load(At::Changes(frame)).await + 1 == changes;
        if !(walked == Some(frame) && is_good) && self.world.with("who brings it walks again") {
            self.leave(page, run).await;
        }
    }

    /// The page for a frame and a place, and its `life`.
    async fn find(&self, frame: usize, place: usize) -> Option<(usize, u64)> {
        let all = self.load(At::ByFrame(frame)).await;
        let these = all & self.load(At::ByAddress(place)).await;
        let these = if self.world.with("by address first") {
            these
        } else {
            all
        };
        for page in numbers(these) {
            let life = self.load(At::Life(page)).await;
            let its = self.load(At::Place(page)).await;
            if its == place_of(frame, place) || !self.world.with("the place it wants") {
                return Some((page, life));
            }
        }
        None
    }

    // 12.6

    async fn new_page(&mut self, frame: usize, place: usize) {
        if self.move_one(frame, place).await {
            return;
        }
        let free = {
            let mut rest = self.world.rest.borrow_mut();
            let free = rest.numbers.iter().position(|is_given| !is_given);
            if let Some(page) = free {
                rest.numbers[page] = true;
            }
            free
        };
        let Some(page) = free else {
            let parked = self.world.rest.borrow_mut().parked.pop();
            if let Some((_, page, at)) = parked {
                let all = self.load(At::Starts(page)).await;
                self.free(page, all, at).await;
            } else {
                let page = self.world.below(NUMBERS as u64) as usize;
                self.drop_page(page).await;
            }
            return self.make_room().await;
        };
        let life = self.load(At::Life(page)).await;
        assert_eq!(life % 2, 1, "a number that nobody has is odd");
        self.store(At::Starts(page), 0).await;
        self.store(At::GoodFor(page), 0).await;
        self.stands(page, life, frame, place).await;
    }

    /// A page has a place from now on. Its `life` is odd, and nobody else changes it.
    async fn stands(&mut self, page: usize, life: u64, frame: usize, place: usize) {
        let run = if self.world.runs {
            NUMBERS + place / PAGES as usize
        } else {
            page
        };
        self.store(At::Global(page), 0).await;
        self.store(At::Named(page), 0).await;
        if self.world.with("not straight at first") {
            self.store(At::Fresh(page), AWAY).await;
        }
        self.store(At::Run(page), run as u64).await;
        self.store(At::GatePc(page), place as u64).await;
        self.store(At::Place(page), place_of(frame, place)).await;
        let bit = 1 << page;
        let in_order = self.world.with("by address first");
        if in_order {
            self.change(At::ByAddress(place), |all| all | bit).await;
        }
        self.change(At::ByFrame(frame), |all| all | bit).await;
        if in_order {
            self.store(At::Life(page), life + 1).await;
        } else {
            self.store(At::Life(page), life + 1).await;
            self.change(At::ByAddress(place), |all| all | bit).await;
        }
        self.comes(page, run, (frame, place)).await;
    }

    // 12.7

    /// Gives a page with the same words another place, if nobody uses it.
    async fn move_one(&mut self, frame: usize, place: usize) -> bool {
        let changes = self.load(At::Changes(frame)).await;
        let mut now = [0; WORDS];
        for (word, now) in now.iter_mut().enumerate() {
            *now = self.load(At::Word(frame, word)).await as u8;
        }
        let has_these = |all: u64| {
            let units = &self.world.rest.borrow().units;
            let mut its = (0..WORDS)
                .filter_map(|word| units[start(all, word)?].map(|unit| unit.says == now[word]));
            all != 0 && its.all(|same| same)
        };
        // One that lost its ways in long enough ago.
        let parked = self.world.rest.borrow().parked.clone();
        for (since, page, at) in parked {
            let all = self.load(At::Starts(page)).await;
            if !has_these(all) || !self.passed(since).await {
                continue;
            }
            {
                let parked = &mut self.world.rest.borrow_mut().parked;
                let Some(n) = parked
                    .iter()
                    .position(|parked| parked.1 == page && parked.0 == since)
                else {
                    continue;
                };
                parked.remove(n);
            }
            self.moves_to(page, at, (frame, place), changes).await;
            return true;
        }
        for page in 0..NUMBERS {
            let life = self.load(At::Life(page)).await;
            let its = self.load(At::Place(page)).await;
            let all = self.load(At::Starts(page)).await;
            if life % 2 == 1 || its == 0 || its == place_of(frame, place) || !has_these(all) {
                continue;
            }
            if self.is_used(page, of_place(its)).await {
                continue;
            }
            self.is_alone(page).await;
            self.lock(page).await;
            if self.load(At::Life(page)).await != life
                || !self.is_in(page, page).await && self.world.with("leaves, then goes")
            {
                self.unlock(page).await;
                continue;
            }
            self.store(At::Life(page), life + 1).await;
            self.barrier("behind odd").await;
            let left = self.take_as_it_goes(page).await;
            let all = self.load(At::Starts(page)).await;
            let units: Vec<usize> = (0..WORDS).filter_map(|word| start(all, word)).collect();
            for &unit in &units {
                self.cut_ways_to(page, unit, true).await;
            }
            let at = of_place(its);
            if self.world.with("a moment behind the cut") {
                self.store(At::Place(page), 0).await;
                self.unlock(page).await;
                self.cut_exits(&units, true).await;
                let moment = self.next().await;
                let run = self.load(At::Run(page)).await as usize;
                self.change(At::Left(run), |left| left.max(moment)).await;
                self.world.rest.borrow_mut().parked.push((moment, page, at));
                return false;
            }
            self.unlock(page).await;
            self.cut_exits(&units, true).await;
            if self.passed(left).await && has_these(all) {
                self.moves_to(page, at, (frame, place), changes).await;
                return true;
            }
            self.store(At::Life(page), life + 2).await;
            return false;
        }
        false
    }

    /// Whoever gets the mark of a run passes over a page that goes. So such a page leaves its run before, with all that
    /// leads to it.
    async fn is_alone(&mut self, page: usize) {
        let run = self.load(At::Run(page)).await as usize;
        if run >= NUMBERS && self.world.with("leaves, then goes") {
            self.leave(page, run).await;
        }
    }

    async fn take_as_it_goes(&mut self, page: usize) -> u64 {
        let run = self.load(At::Run(page)).await as usize;
        self.take(run, |_, _, _, _| true).await
    }

    /// Whether a set that has a mark for it leads there. Else a page alone loses the mark.
    async fn is_used(&mut self, page: usize, (frame, place): (usize, usize)) -> bool {
        let run = self.load(At::Run(page)).await as usize;
        for cpu in 0..self.world.cpus {
            for set in 0..SETS {
                if self.load(At::Mark(cpu, set, run)).await == 0 {
                    continue;
                }
                let of = self.load(At::Whose(cpu, set)).await;
                let Some(of) = self.program(of) else {
                    return true;
                };
                let leads = self.walk_as(of, place).await;
                if leads.is_some_and(|leads| leads.0 == frame) {
                    return true;
                }
                if run < NUMBERS {
                    self.take(run, |its, other, _, _| (its, other) == (cpu, set))
                        .await;
                }
            }
        }
        false
    }

    async fn moves_to(
        &mut self,
        page: usize,
        from: (usize, usize),
        (frame, place): (usize, usize),
        changes: u64,
    ) {
        let bit = 1 << page;
        self.change(At::ByFrame(from.0), |all| all & !bit).await;
        self.change(At::ByAddress(from.1), |all| all & !bit).await;
        {
            let units = &mut self.world.rest.borrow_mut().units;
            for unit in units.iter_mut().flatten().filter(|unit| unit.page == page) {
                unit.place = place;
            }
        }
        self.store(At::GoodFor(page), changes + 1).await;
        let life = self.load(At::Life(page)).await;
        self.stands(page, life, frame, place).await;
        let hints = core::mem::take(&mut self.world.rest.borrow_mut().hints[page]);
        for hint in hints {
            self.try_hint(page, hint).await;
        }
    }

    /// Links by a hint, or gives that to the other page, which may move as well.
    async fn try_hint(&mut self, page: usize, hint: Hint) {
        let Hint { exit, from, to } = hint;
        if self.change(At::Lock(to), |_| 1).await != 0 {
            return;
        }
        // Memory that was given away is still that of `from` until this vCPU is quiet, if it is so now.
        let stands = !self.world.with("a hint's source first") || self.stands_in(exit, from).await;
        let its = self.world.rest.borrow().units[exit];
        let mut fits = false;
        if let (true, Some(its)) = (stands, its) {
            let life = self.load(At::Life(to)).await;
            let (_, place) = of_place(self.load(At::Place(to)).await);
            let start = start(self.load(At::Starts(to)).await, its.word);
            fits = its.place + 1 == place || !self.world.with("a hint's address");
            if let (true, true, Some(unit)) = (fits, life % 2 == 0, start) {
                self.link_to(exit, from, to, unit).await;
            }
        }
        self.unlock(to).await;
        if stands && !fits {
            let other = if page == from { to } else { from };
            self.world.rest.borrow_mut().hints[other].push(hint);
        }
    }

    /// Whether this unit is one of the page.
    async fn stands_in(&self, unit: usize, page: usize) -> bool {
        let life = self.load(At::Life(page)).await;
        let all = self.load(At::Starts(page)).await;
        life % 2 == 0 && (0..WORDS).any(|word| start(all, word) == Some(unit))
    }

    /// Waits a little, so that others let go of what was dropped.
    async fn make_room(&mut self) {
        for cpu in (0..self.world.cpus).filter(|&cpu| cpu != self.me) {
            self.store(At::Asked(cpu), 1).await;
        }
        self.quiet_and_look().await;
        self.pause().await;
        self.settle().await;
    }

    async fn translate(&mut self, page: usize, word: usize) {
        let life = self.load(At::Life(page)).await;
        let its = self.load(At::Place(page)).await;
        if life % 2 == 1 {
            return;
        }
        let (frame, place) = of_place(its);
        let changes = self.load(At::Changes(frame)).await;
        let says = self.load(At::Word(frame, word)).await as u8;
        let unit = {
            let mut rest = self.world.rest.borrow_mut();
            let free = rest.units.iter().position(Option::is_none);
            if let Some(unit) = free {
                rest.units[unit] = Some(Unit {
                    page,
                    place,
                    word,
                    says,
                });
            }
            free
        };
        // It may need memory for what it does, and wait for that.
        if self.world.below(4) == 0 {
            self.quiet_and_look().await;
        }
        let Some(unit) = unit else {
            let other = self.world.below(NUMBERS as u64) as usize;
            if other != page {
                self.drop_page(other).await;
            }
            return self.make_room().await;
        };
        self.lock(page).await;
        let lives =
            self.load(At::Life(page)).await == life && self.load(At::Place(page)).await == its;
        let is_good = self.load(At::Changes(frame)).await == changes
            && self.load(At::GoodFor(page)).await == changes + 1;
        let all = self.load(At::Starts(page)).await;
        let goes = !lives && self.world.with("a unit's life again")
            || !is_good && self.world.with("a unit's changes again")
            || start(all, word).is_some();
        if goes {
            self.world.rest.borrow_mut().units[unit] = None;
        } else {
            self.store(At::Link(unit), 0).await;
            self.store(At::To(unit), 0).await;
            let mut new = [start(all, 0), start(all, 1)];
            new[word] = Some(unit);
            for (to, other) in new.into_iter().enumerate() {
                let straight = other.map_or(0, |other| other as u64 + 1);
                self.store(At::Straight(unit, to), straight).await;
                if let Some(other) = other {
                    self.store(At::Straight(other, word), unit as u64 + 1).await;
                }
            }
            self.store(At::Starts(page), starts(new)).await;
        }
        self.unlock(page).await;
    }

    // 12.5

    /// Has nothing lead to a unit any more. The caller has the page's lock, and has stored other `starts`.
    async fn cut_ways_to(&mut self, page: usize, unit: usize, moves: bool) {
        let its = self.world.rest.borrow().units[unit].expect("a unit that goes was there");
        if self.world.with("straight links are cut") {
            for other in 0..UNITS {
                let other_page = self.world.rest.borrow().units[other].map(|other| other.page);
                let straight = At::Straight(other, its.word);
                if other_page == Some(page) && self.load(straight).await == unit as u64 + 1 {
                    self.store(straight, 0).await;
                }
            }
        }
        self.cut_from_outside(page, unit, moves).await;
    }

    async fn cut_from_outside(&mut self, page: usize, unit: usize, moves: bool) {
        let its = self.world.rest.borrow().units[unit].expect("a unit that goes was there");
        let exits = self.world.rest.borrow().lists[page].clone();
        for exit in exits {
            if leads(self.load(At::Link(exit)).await, page, unit) {
                let from = self.world.rest.borrow().units[exit].map(|unit| unit.page);
                let from = from.expect("a cut in memory that was given away");
                self.store(At::Link(exit), 0).await;
                self.store(At::To(exit), 0).await;
                let mut rest = self.world.rest.borrow_mut();
                rest.lists[page].remove(&exit);
                if moves {
                    rest.hints[from].push(Hint {
                        exit,
                        from,
                        to: page,
                    });
                }
            }
        }
        for cpu in 0..self.world.cpus {
            let entry = At::Entry(cpu, its.place, its.word);
            if leads(self.load(entry).await, page, unit) {
                self.store(entry, 0).await;
            }
        }
    }

    /// Takes the exits of units out of others' lists, one lock at a time.
    async fn cut_exits(&mut self, units: &[usize], moves: bool) {
        for &unit in units {
            while let Some(to) = (self.load(At::To(unit)).await as usize).checked_sub(1) {
                self.lock(to).await;
                if self.load(At::To(unit)).await == to as u64 + 1 {
                    {
                        let mut rest = self.world.rest.borrow_mut();
                        rest.lists[to].remove(&unit);
                        if let (true, Some(its)) = (moves, rest.units[unit]) {
                            let from = its.page;
                            rest.hints[to].push(Hint {
                                exit: unit,
                                from,
                                to,
                            });
                        }
                    }
                    self.store(At::Link(unit), 0).await;
                    self.store(At::To(unit), 0).await;
                }
                self.unlock(to).await;
            }
        }
    }

    /// The same for units that go, and frees them in time.
    async fn retire(&mut self, units: Vec<usize>) {
        self.cut_exits(&units, false).await;
        if !units.is_empty() {
            let moment = if self.world.with("a moment before the memory") {
                self.next().await
            } else {
                0
            };
            let later = units.into_iter().map(|unit| (moment, Then::Unit(unit)));
            self.world.rest.borrow_mut().later.extend(later);
        }
    }

    async fn compare(&mut self, page: usize, life: u64) {
        self.lock(page).await;
        let its = self.load(At::Place(page)).await;
        if self.load(At::Life(page)).await != life {
            return self.unlock(page).await;
        }
        let (frame, _) = of_place(its);
        let changes = self.load(At::Changes(frame)).await;
        let mut now = [0; WORDS];
        for (word, now) in now.iter_mut().enumerate() {
            *now = self.load(At::Word(frame, word)).await as u8;
        }
        let all = self.load(At::Starts(page)).await;
        let (mut stay, mut go) = ([None; WORDS], Vec::new());
        for (word, stay) in stay.iter_mut().enumerate() {
            let Some(unit) = start(all, word) else {
                continue;
            };
            let its = self.world.rest.borrow().units[unit].expect("a unit in `starts` is there");
            if its.says == now[word] {
                *stay = Some(unit);
            } else {
                go.push(unit);
            }
        }
        if !self.world.with("good for comes last") {
            self.store(At::GoodFor(page), changes + 1).await;
        }
        if !go.is_empty() {
            self.store(At::Starts(page), starts(stay)).await;
            self.barrier("behind starts").await;
            for &unit in &go {
                self.cut_ways_to(page, unit, false).await;
            }
        }
        if self.world.with("good for comes last") {
            self.store(At::GoodFor(page), changes + 1).await;
        }
        self.unlock(page).await;
        self.barrier("before the exits").await;
        self.retire(go).await;
    }

    async fn drop_page(&mut self, page: usize) {
        self.is_alone(page).await;
        self.lock(page).await;
        let life = self.load(At::Life(page)).await;
        if life % 2 == 1 || !self.is_in(page, page).await && self.world.with("leaves, then goes") {
            return self.unlock(page).await;
        }
        if self.world.with("odd first") {
            self.store(At::Life(page), life + 1).await;
        }
        self.barrier("behind odd").await;
        self.take_as_it_goes(page).await;
        if !self.world.with("odd first") {
            self.store(At::Life(page), life + 1).await;
        }
        let (frame, place) = of_place(self.load(At::Place(page)).await);
        // Whoever asks makes another page meanwhile. This one is in the indexes until he has been quiet.
        if self.world.with("a page that goes has no place") {
            self.store(At::Place(page), 0).await;
        }
        let all = self.load(At::Starts(page)).await;
        for unit in (0..WORDS).filter_map(|word| start(all, word)) {
            self.cut_ways_to(page, unit, false).await;
        }
        self.unlock(page).await;
        self.barrier("before the exits").await;
        if !self.world.with("out of the indexes last") {
            let bit = 1 << page;
            self.change(At::ByFrame(frame), |all| all & !bit).await;
            self.change(At::ByAddress(place), |all| all & !bit).await;
        }
        self.free(page, all, (frame, place)).await;
    }

    /// Nothing leads to the page any more.
    async fn free(&mut self, page: usize, all: u64, (frame, place): (usize, usize)) {
        let units = (0..WORDS).filter_map(|word| start(all, word)).collect();
        self.retire(units).await;
        let moment = self.next().await;
        let run = self.load(At::Run(page)).await as usize;
        self.change(At::Left(run), |left| left.max(moment)).await;
        let then = Then::Number(page, frame, place);
        let later = &mut self.world.rest.borrow_mut().later;
        if self.world.with("a moment before the number") {
            later.push_back((moment, then));
        } else {
            later.push_front((0, then));
        }
    }

    async fn look_if_in_doubt(&mut self) {
        while self.load(At::Doubt(self.me, self.set)).await != 0 {
            self.look_through().await;
        }
    }

    async fn look_through(&mut self) {
        if self.world.with("doubt goes first") {
            self.change(At::Doubt(self.me, self.set), |_| 0).await;
        }
        for run in 0..RUNS {
            if self.load(At::Mark(self.me, self.set, run)).await == 0 {
                self.forgets(run);
                continue;
            }
            for page in 0..NUMBERS {
                if self.load(At::Run(page)).await == run as u64 {
                    self.look_at(page).await;
                }
            }
        }
        if !self.world.with("doubt goes first") {
            // Here it matters most that others go on.
            self.world.naps[self.me].set(Some(0));
            self.change(At::Doubt(self.me, self.set), |_| 0).await;
        }
    }

    /// A run without a mark may have pages that this set has walked to before what is looked at now.
    fn forgets(&mut self, run: usize) {
        if self.world.with("reads anew without a mark") {
            self.read[self.set][run] = None;
        }
    }

    async fn look_at(&mut self, page: usize) {
        let run = self.load(At::Run(page)).await as usize;
        let mark = self.load(At::Mark(self.me, self.set, run)).await;
        if mark == 0 {
            return self.forgets(run);
        }
        let life = self.load(At::Life(page)).await;
        let its = self.load(At::Place(page)).await;
        let (frame, place) = of_place(its);
        if life % 2 == 1 {
            // Nothing leads to it any more. The mark of a run is for the others.
            if run < NUMBERS {
                self.take_own(run).await;
            }
            return;
        }
        let walked = self.walk(place).await;
        if run >= NUMBERS && walked.map(|walked| walked.0) != Some(frame) {
            return self.leave(page, run).await;
        }
        let is_right = walked == Some((frame, mark == 2)) || run >= NUMBERS && mark == 2;
        let is_good = self.load(At::GoodFor(page)).await == self.load(At::Changes(frame)).await + 1;
        if !(is_right && is_good) {
            self.take_own(run).await;
            self.read[self.set][run] = None;
        }
    }

    async fn tlbi(&mut self, drop: Drop, all: bool) {
        self.world.arm.borrow_mut().tlbi(self.me, drop, all);
        if all && !matches!(drop, Drop::Code(_)) {
            self.change(At::Tlbis, |n| n + 1).await;
        }
        self.barrier("before the pages").await;
        match drop {
            Drop::Code(frame) | Drop::Line(frame) => {
                let frame = frame_at(frame);
                self.change(At::Changes(frame), |n| n + 1).await;
                for page in numbers(self.load(At::ByFrame(frame)).await) {
                    let run = self.load(At::Run(page)).await as usize;
                    self.log(run, page).await;
                    let moment = self.take(run, |_, _, _, _| true).await;
                    self.queued = self.queued.max(moment);
                }
            }
            Drop::Page { va, asid, .. } => {
                let place = (0..PLACES).find(|&place| address(place) == va);
                let place = place.expect("an address that a history may name");
                for page in numbers(self.load(At::ByAddress(place)).await) {
                    if all {
                        let hits = |_, _, of: Option<u16>, mark| {
                            asid.is_none()
                                || of == asid
                                || mark == 2 && self.world.with("global for every ASID")
                        };
                        let run = self.load(At::Run(page)).await as usize;
                        if self.world.with("the log first") {
                            self.log(run, page).await;
                        }
                        self.change(At::Named(page), |n| n + 1).await;
                        let moment = self.take(run, hits).await;
                        if !self.world.with("the log first") {
                            self.log(run, page).await;
                        }
                        self.queued = self.queued.max(moment);
                    } else {
                        self.look_at(page).await;
                    }
                }
                if !all {
                    self.doubt_others().await;
                }
            }
            Drop::Pages { .. } => unreachable!("no history here has one"),
            Drop::All | Drop::Asid(_) if all => {
                let mut is_used = false;
                let mut sets = Vec::new();
                for cpu in 0..self.world.cpus {
                    for set in 0..SETS {
                        let of = self.load(At::Whose(cpu, set)).await;
                        let of = self.program(of).map(|of| of.0);
                        if !matches!(drop, Drop::Asid(asid) if of != Some(asid)) {
                            self.store(At::Doubt(cpu, set), 1).await;
                            sets.push((cpu, set));
                        }
                    }
                }
                self.barrier("behind doubt").await;
                for (cpu, set) in sets {
                    is_used |= self.load(At::InUse(cpu)).await == set as u64 + 1;
                }
                if is_used {
                    self.queued = self.next().await;
                }
                self.look_if_in_doubt().await;
            }
            Drop::All | Drop::Asid(_) => {
                self.doubt_others().await;
                self.look_through().await;
            }
        }
        // Another one may have taken its own mark a moment ago, with this vCPU still in the page.
        if !all && self.world.with("its own TLBI lets go") {
            self.let_go();
        }
    }

    async fn doubt_others(&self) {
        for set in (0..SETS).filter(|&set| set != self.set) {
            self.store(At::Doubt(self.me, set), 1).await;
        }
    }

    async fn dsb(&mut self) {
        self.barrier("dsb").await;
        let queued = core::mem::take(&mut self.queued);
        if queued != 0 {
            self.quiet().await;
            for cpu in (0..self.world.cpus).filter(|&cpu| cpu != self.me) {
                self.store(At::Asked(cpu), 1).await;
            }
            while !self.passed(queued).await {
                self.quiet().await;
                self.pause().await;
            }
            self.look_if_in_doubt().await;
        }
        self.world.arm.borrow_mut().done(self.me);
    }

    async fn switch(&mut self, to: Program) {
        self.world.arm.borrow_mut().program(self.me, to);
        self.now = to;
        self.switches += 1;
        let number = self.world.programs.iter().position(|&its| its == to);
        let number = number.expect("one of all") as u64 + 1;
        let mut its = None;
        for set in 0..SETS {
            if self.load(At::Whose(self.me, set)).await == number {
                its = Some(set);
            }
        }
        let others = (0..SETS).filter(|&set| set != self.set);
        let oldest = others.min_by_key(|&set| self.used[set]).expect("two sets");
        let set = its.unwrap_or(oldest);
        if its.is_none() {
            self.store(At::Whose(self.me, set), 0).await;
            for run in 0..RUNS {
                self.store(At::Mark(self.me, set, run), 0).await;
            }
            if self.world.with("another space reads anew") {
                self.read[set] = [None; RUNS];
            }
            self.store(At::Whose(self.me, set), number).await;
            self.barrier("behind whose").await;
        }
        self.used[set] = self.switches;
        self.set = set;
        self.store(At::InUse(self.me), set as u64 + 1).await;
        self.barrier("behind in use").await;
        if self.world.with("doubt at a switch") {
            self.look_if_in_doubt().await;
        }
        self.let_go();
    }

    /// Nobody waits for it meanwhile, and it takes no step that others wait for.
    async fn sleep(&mut self) {
        self.store(At::InUse(self.me), 0).await;
        self.store(At::Seen(self.me), AWAY).await;
        for _ in 0..self.world.below(40) {
            self.pause().await;
        }
        if self.world.with("who wakes has let go") {
            self.quiet().await;
        } else {
            let now = self.load(At::Now).await;
            self.store(At::Seen(self.me), now).await;
            self.barrier("behind quiet").await;
        }
        self.store(At::InUse(self.me), self.set as u64 + 1).await;
        self.barrier("behind in use").await;
        self.look_if_in_doubt().await;
    }

    // 12.8

    /// Links the exit of the unit that this vCPU has just left.
    async fn link(&mut self, exit: usize, page: usize, unit: usize) {
        if self.change(At::Lock(page), |_| 1).await != 0 {
            return;
        }
        let from = self.world.rest.borrow().units[exit].expect("this vCPU was in it");
        let life = self.load(At::Life(page)).await;
        let its = self.load(At::Starts(page)).await;
        if life % 2 == 0 && start(its, from.word) == Some(unit) {
            self.link_to(exit, from.page, page, unit).await;
        }
        self.unlock(page).await;
    }

    /// The caller has the lock of the page that it leads to.
    async fn link_to(&mut self, exit: usize, from: usize, page: usize, unit: usize) {
        let run = self.load(At::Run(page)).await as usize;
        if !self.is_in(page, run).await {
            return;
        }
        let has_passed = run >= NUMBERS && self.passed(self.load(At::Fresh(page)).await).await;
        let too_early = !self.world.with("the source's run behind the claim");
        let was_in = too_early && self.is_in(from, run).await;
        if too_early {
            self.world.naps[self.me].set(Some(0));
        }
        let claim = |to| if to == 0 { page as u64 + 1 } else { to };
        if self.change(At::To(exit), claim).await != 0 {
            return;
        }
        // Who leaves says so first, and then cuts what has a claim.
        let is_straight = has_passed
            && if too_early {
                was_in
            } else {
                self.is_in(from, run).await
            };
        self.world.rest.borrow_mut().lists[page].insert(exit);
        let its = self.world.rest.borrow().units[exit].map(|unit| unit.page);
        assert_eq!(its, Some(from), "a link in memory that was given away");
        let straight = if is_straight { STRAIGHT } else { 0 };
        self.store(At::Link(exit), gate(page, unit, run) | straight)
            .await;
        self.barrier("behind a link").await;
        if !self.stands_in(exit, from).await && self.world.with("the source again") {
            self.world.rest.borrow_mut().lists[page].remove(&exit);
            self.store(At::Link(exit), 0).await;
            self.store(At::To(exit), 0).await;
        }
    }

    /// Has a link go past the gate once all that are in the run have found the page. This vCPU is in the exit's unit.
    async fn straighten(&mut self, exit: usize, from: usize, to: u64) {
        let ((page, _), run) = (of_place(to), run_of(to));
        if run < NUMBERS || self.change(At::Lock(page), |_| 1).await != 0 {
            return;
        }
        let stands = self.load(At::Link(exit)).await == to;
        let are_in = self.is_in(page, run).await && self.is_in(from, run).await;
        if stands && are_in && self.passed(self.load(At::Fresh(page)).await).await {
            // It has a claim: if the source leaves from now on, it waits for this lock and cuts it.
            self.store(At::Link(exit), to | STRAIGHT).await;
        }
        self.unlock(page).await;
    }

    // What programs do.

    /// It is in this unit now, for this ARM address.
    async fn enter(&mut self, unit: usize, (place, word): (usize, usize)) {
        self.here = Some(unit);
        self.step().await;
        let me = self.me;
        let its = self.world.rest.borrow().units[unit];
        let its =
            its.unwrap_or_else(|| panic!("vCPU {me} runs what was given away at {place}.{word}"));
        assert_eq!(
            (its.place, its.word),
            (place, word),
            "vCPU {me} has another address"
        );
        let may = self.world.arm.borrow().finds(me, address(place));
        let said = self.world.said.borrow();
        let says = may.iter().map(|&(frame, version)| {
            let versions = &said[frame_at(frame)];
            versions[usize::from(version)][word]
        });
        let says: BTreeSet<u8> = says.collect();
        assert!(
            says.contains(&its.says),
            "vCPU {me} runs {} of page {} at {place}.{word}, where it may only find {says:?}, of {may:x?}",
            its.says,
            its.page,
        );
    }

    async fn run(&mut self, place: usize, word: usize) {
        let at = (place, word);
        let from = self.here.map(|here| {
            let its = self.world.rest.borrow().units[here];
            let its = its.unwrap_or_else(|| panic!("vCPU {} is in what was given away", self.me));
            (here, its)
        });
        let mut exit = None;
        if let Some((here, its)) = from {
            if its.place == place {
                let to = self.load(At::Straight(here, word)).await as usize;
                if let Some(to) = to.checked_sub(1) {
                    return self.enter(to, at).await;
                }
            } else if (its.place + 1, its.word) == at {
                exit = Some(here);
                let to = self.load(At::Link(here)).await;
                if to != 0 && to & STRAIGHT == 0 && self.world.runs && self.world.below(2) == 0 {
                    self.straighten(here, its.page, to).await;
                }
                if to != 0 && self.through(to, at).await {
                    return;
                }
            }
        }
        let entry = self.load(At::Entry(self.me, place, word)).await;
        if entry != 0 && self.through(entry, at).await {
            return;
        }
        let quiets = self.quiets;
        let Some((page, unit)) = self.ask(place, word).await else {
            self.here = None;
            return;
        };
        if let Some(exit) = exit
            && quiets == self.quiets
            && self.here == Some(exit)
        {
            self.link(exit, page, unit).await;
        }
        self.enter(unit, at).await;
    }

    /// Through a gate, if it is open.
    async fn through(&mut self, to: u64, at: (usize, usize)) -> bool {
        let (page, unit) = of_place(to);
        let is_open =
            to & STRAIGHT != 0 || self.load(At::Mark(self.me, self.set, run_of(to))).await != 0;
        if is_open {
            self.enter(unit, at).await;
        } else {
            let pc = self.load(At::GatePc(page)).await as usize;
            assert_eq!(
                pc, at.0,
                "vCPU {} is sent to another address by a shut gate",
                self.me
            );
        }
        is_open
    }

    async fn answer(&mut self) {
        if self.change(At::Asked(self.me), |_| 0).await != 0 {
            self.quiet_and_look().await;
        }
    }

    async fn go(mut self, list: Vec<Do>) {
        self.quiet_and_look().await;
        for next in list {
            self.answer().await;
            match next {
                Do::Run(place, word) => self.run(place, word).await,
                Do::Call(place, word) => {
                    let from = self
                        .here
                        .and_then(|here| self.world.rest.borrow().units[here]);
                    if let Some(from) = from {
                        self.returns.push(((from.place, from.word), self.here));
                    }
                    self.run(place, word).await;
                }
                Do::Ret => match self.returns.pop() {
                    Some((at, Some(host))) => self.enter(host, at).await,
                    Some(((place, word), None)) => self.run(place, word).await,
                    None => {}
                },
                Do::Write(at, entry) => {
                    self.world.arm.borrow_mut().write(self.me, at, entry);
                    self.store(At::Arm(at), entry).await;
                }
                Do::Code(frame, word, says) => {
                    let last = self.world.said.borrow()[frame].last().copied();
                    let mut now = last.expect("every frame says something");
                    now[word] = says;
                    self.world.writes_code(self.me, frame, now);
                    self.store(At::Word(frame, word), says.into()).await;
                }
                Do::Tlbi(drop, all) => self.tlbi(drop, all).await,
                Do::Dsb => self.dsb().await,
                Do::Program(to) => self.switch(to).await,
                Do::Sleep => self.sleep().await,
                Do::Room(page) => self.drop_page(page).await,
                Do::Tell => {
                    self.change(At::Told, |n| n + 1).await;
                }
                Do::Await(times) => {
                    while self.load(At::Told).await < times as u64 {
                        self.answer().await;
                        self.pause().await;
                    }
                }
            }
            self.settle().await;
        }
        self.let_go();
        self.store(At::Seen(self.me), AWAY).await;
        self.barrier("away").await;
    }
}

/// Runs a history in one order, by its number. It panics where a vCPU runs what it may not. Returns the steps.
fn run(history: &History, order: u64, without: &'static str) -> u64 {
    let count = history.cpus.len();
    let first: Vec<Program> = history.cpus.iter().map(|cpu| cpu.0).collect();
    let next = history.cpus.iter().flat_map(|cpu| &cpu.1);
    let next = next.filter_map(|next| match next {
        Do::Program(to) => Some(*to),
        _ => None,
    });
    let programs: BTreeSet<Program> = first.iter().copied().chain(next).collect();
    let programs: Vec<Program> = programs.into_iter().collect();
    assert!(count <= CPUS, "{count} vCPUs");
    let mut now = vec![0; KINDS * KIND];
    let says = |n: usize| [n as u8 * 2, n as u8 * 2 + 1];
    let entries = history.words.iter().map(|(&at, &to)| (At::Arm(at), to));
    let words = (0..FRAMES * WORDS).map(|n| (At::Word(n / WORDS, n % WORDS), n as u64));
    let lives = (0..NUMBERS).map(|page| (At::Life(page), 1));
    let its = first.iter().enumerate().flat_map(|(cpu, its)| {
        let number = programs.iter().position(|program| program == its);
        let number = number.map_or(0, |number| number as u64 + 1);
        [
            (At::Whose(cpu, 0), number),
            (At::InUse(cpu), 1),
            (At::Seen(cpu), AWAY),
        ]
    });
    for (at, what) in entries
        .chain(words)
        .chain(lives)
        .chain(its)
        .chain([(At::Now, 1)])
    {
        now[at.index()] = what;
    }
    let world = World {
        memory: RefCell::new(Memory {
            now,
            late: vec![VecDeque::new(); count],
        }),
        rest: RefCell::new(Rest {
            units: vec![None; UNITS],
            lists: vec![BTreeSet::new(); NUMBERS],
            hints: vec![Vec::new(); NUMBERS],
            numbers: vec![false; NUMBERS],
            later: VecDeque::new(),
            parked: Vec::new(),
        }),
        arm: RefCell::new(Cpus::new(history.words.clone(), &first)),
        said: RefCell::new((0..FRAMES).map(|n| vec![says(n)]).collect()),
        programs,
        steps: Cell::new(0),
        random: Cell::new((order + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)),
        waits: Cell::new(false),
        naps: vec![Cell::new(None); count],
        cpus: count,
        runs: history.runs,
        without,
    };
    world.below(1);
    let mut tasks: Vec<Option<Pin<Box<dyn Future<Output = ()> + '_>>>> = Vec::new();
    for (me, (now, list)) in history.cpus.iter().enumerate() {
        let vcpu = Vcpu {
            world: &world,
            me,
            now: *now,
            set: 0,
            here: None,
            returns: Vec::new(),
            queued: 0,
            quiets: 0,
            used: [0; SETS],
            switches: 0,
            read: [[None; RUNS]; SETS],
        };
        tasks.push(Some(Box::pin(vcpu.go(list.clone()))));
    }
    // One of so many steps goes to another vCPU, and one of so many has this one stand still for a while.
    let one_in = [2, 4, 10, 30, 80, 10, 30, 200][order as usize % 8];
    let naps = [0, 0, 0, 0, 60, 30, 20, 60][order as usize % 8];
    let mut until = vec![0; count];
    let mut on = 0;
    let mut context = Context::from_waker(Waker::noop());
    while tasks.iter().any(Option::is_some) {
        let step = world.steps.get() + 1;
        world.steps.set(step);
        assert!(step < 300_000, "everybody waits");
        world.drain_due();
        let left = world.naps[on].get();
        world.naps[on].set(left.and_then(|left| left.checked_sub(1)));
        let naps_now = left == Some(0) || naps != 0 && world.below(naps) == 0;
        if naps_now {
            until[on] = step + [10, 40, 150, 600][world.below(4) as usize];
        }
        if tasks[on].is_none() || world.waits.take() || naps_now || world.below(one_in) == 0 {
            let there: Vec<usize> = (0..count).filter(|&n| tasks[n].is_some()).collect();
            let awake: Vec<usize> = there
                .iter()
                .copied()
                .filter(|&n| until[n] <= step)
                .collect();
            let these = if awake.is_empty() { &there } else { &awake };
            on = these[world.below(these.len() as u64) as usize];
        }
        if let Some(task) = &mut tasks[on]
            && task.as_mut().poll(&mut context).is_ready()
        {
            tasks[on] = None;
        }
    }
    world.steps.get()
}

/// Those that panic here say so where they were started.
fn say_nothing_of_these() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            if !IS_TRIED.get() {
                hook(panic);
            }
        }));
    });
}

std::thread_local! {
    static IS_TRIED: Cell<bool> = const { Cell::new(false) };
}

/// Runs it, or says what is wrong.
fn went(history: &History, order: u64, without: &'static str) -> Result<u64, String> {
    say_nothing_of_these();
    IS_TRIED.set(true);
    let ran = catch_unwind(AssertUnwindSafe(|| run(history, order, without)));
    IS_TRIED.set(false);
    ran.map_err(|panic| {
        let text = panic.downcast_ref::<String>().cloned();
        let or = || panic.downcast_ref::<&str>().map(|&text| text.into());
        text.or_else(or).unwrap_or_default()
    })
}
