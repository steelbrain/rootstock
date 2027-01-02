//! The loop around translated code (docs/interfaces.md, sections 5 and 6): it finds or makes the unit
//! for an ARM address, enters it, and does what it asks for. The monitor and the test hosts share it.
#![no_std]
extern crate alloc;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod exchange;
mod exits;
mod host;
mod registers;
pub mod renew;
mod slots;
#[cfg(test)]
mod tests;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::Cell;
use core::sync::atomic::{Ordering::SeqCst, fence};

use cache::store::{Kept, PageDigest};
use cache::{
    Addresses, Asked, BREAKPOINTS, Cache, ExitId, Found, Image, Key, Look, Lookups, Middle, Moment,
    Origin, PlaceError, SiteId, Table, Took, Walks, WayBack, is_read_again,
};
use regret::{Bound, locks};
use state::host::{ADDED, RETURNS};
use state::{Cpu, Plan, Ready, Vcpu, wide};
use unit::notes::Notes;
use unit::{AWAY, Ctx, FlagsAt, Malformed, SpaceId, Stub, Unit, Words};

use exits::{Behind, Exit, Exits, RowStart};
use registers::Moves;
use slots::Slots;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub use exchange::exchange;
pub use host::{
    Access, AfterFault, CodePage, Exception, Fault, Frame, Host, Left, Memory, Next, PAGE_WORDS,
    Part, Reach, SysReg, Translate, Undone,
};
pub use registers::{Aside, Homes, give, have_been_asked, take};
pub use unit::{Hints, NoPeek, Peek};

/// Why a vCPU does not go on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stopped {
    /// The host said so ([`Next::Leave`]).
    Left,
    /// The code areas do not hold even one unit, or the tables' not one table.
    NoRoom,
    /// The translator made what is no unit.
    Malformed(Malformed),
    /// It made a unit that cannot be placed, or that has no entry where it was asked to.
    Unit(Option<PlaceError>),
    /// Translated code left at a host address that is in no unit.
    Lost(u64),
}

/// One vCPU's way through translated code.
pub struct Runtime<'a> {
    cache: &'a Cache,
    addresses: &'a dyn Addresses,
    kept: Option<&'a Kept<'a>>,
    /// The vCPU's number.
    number: usize,
    frame: Box<Frame>,
    words: Box<[u32; PAGE_WORDS]>,
    unit: Unit,
    /// What the return stacks of the vCPU hold and [`Private::ready`](state::Private::ready) says is from
    /// before the last `quiet`.
    stale: [bool; 2],
    /// The moment of the last `quiet`, and what was current then.
    seen: Option<(Moment, SpaceId)>,
    /// The lookup tables last used in EL0 and EL1: nearly every system call goes from one to the other and
    /// back.
    tables: [Option<Table>; 2],
    /// [`Cache::tables_dropped`], from before they were asked for.
    dropped: u64,
    /// Why the vCPU comes for the code of an address.
    asks: Asks,
    /// An interruption came at a place where it could not be taken.
    interrupted: bool,
    /// The vCPU does one instruction, for [`Ctx::SINGLE_STEP`], and comes back whatever that is.
    steps: bool,
    /// The vCPU has [`Ctx::POINTS`], and came by [`Runtime::go`], so what `breaks` says is so. It takes no short way out of a unit, as with `steps`.
    has_points: bool,
    /// Where it has breakpoints, and those that the cache was told of last. These may be more: a debugger mostly takes one away to go on from there, and has
    /// it back behind that instruction.
    breaks: [Option<u64>; BREAKPOINTS],
    told_breaks: [Option<u64>; BREAKPOINTS],
    /// That instruction isn't done: the vCPU has come back to do it, or what is left of it, once more.
    undone: bool,
    /// The word of the last such instruction, and where it led.
    stepped: Option<(u64, u32)>,
    /// Since when it has been getting code that nobody had at hand, if it did so when it last looked for some.
    gets_code: Option<u64>,
    /// The same for room.
    room_since: Option<u64>,
    /// The address for which it was making room as it was called, and what it had done for that. So it goes on there when it asks again
    /// behind that.
    tried: Option<(u64, Tried)>,
    /// What it waited for last, for which it has asked all others to let go.
    asked: Option<Moment>,
    float_traps: u64,
    traps: Traps,
    exits: Exits<'a>,
    slots: Slots,
    /// Where the vCPU was stopped or has come back to lately in the middle of units, by [`place_of`] the address. Many are places that it
    /// comes back to again and again, as a kernel's copy from a program.
    places: Box<[Option<Came>]>,
    /// The words of the page that is translated whose units take tags out.
    tagged: Vec<u16>,
    /// And those that end the unit. Like the other lists not here itself, as this is a part of the frame that all else of the vCPU stands on.
    ends: Box<Words>,
    /// And of these, those that end it in the middle of a loop too.
    splits: Box<Words>,
    known: Box<Known>,
}

/// What the translation file knows of the page that a vCPU translated last: which ways its branches go.
struct Known {
    page: Option<(PageDigest, Ctx)>,
    /// There is something.
    is_any: bool,
    ways: [Words; 2],
}

impl Known {
    /// The same for this page. What is learned of it while the vCPU translates nothing else stays unseen: [`renew`](renew::renew) is there for that.
    fn ways(
        &mut self,
        kept: &Kept<'_>,
        page: (PageDigest, Ctx),
        words: &[u32],
    ) -> Option<[&Words; 2]> {
        if self.page != Some(page) {
            let profile = kept.profile(page.0, page.1);
            let notes = profile.and_then(|profile| Notes::decode(profile.bytes(), words));
            if let Some(notes) = &notes {
                self.ways = notes.all_ways(words);
            }
            self.is_any = notes.is_some();
            self.page = Some(page);
        }
        let [on, jumped] = &self.ways;
        self.is_any.then_some([on, jumped])
    }
}

/// How often a unit or a table finds the cache full, though room was just made, before there is none for
/// it. For a unit the cache first makes room in one piece, eight times at most, and then an eighth of it goes each time, so by the end
/// everything has gone several times.
/// Fewer would do for a single vCPU; others may fill the room first.
const TRIES: u32 = 32;
/// So often it stops as soon as the vCPU is called, and comes back to it. Then it hears nothing until it has some room, and as many times it
/// goes on with little. What was stopped is none of the tries for which more goes each time: a vCPU that is called all the time, as others
/// call it that want room too, would throw out an eighth of everything for one unit.
const STOPS: u32 = 8;

/// What a vCPU has done for one unit that finds no room.
#[derive(Clone, Copy, Default)]
struct Tried {
    /// How often it made room and waited until that was free.
    tries: u32,
    /// How often it was called meanwhile, so that it did so in part.
    stopped: u32,
    /// How often it gave some of the notes back.
    gave: u32,
}
/// So many jumps go by the second lookup table until one comes here, for the first one to get its address: a hundredth of the
/// time that this takes is not much, and what is jumped to again and again is there soon.
pub const SECONDS: u32 = 128;

const PLACES: usize = 128;

/// A place in the middle of a unit where the vCPU was stopped or has come back to, with all that it takes to go on there: to
/// look for the row once more, and tell where it has the registers, costs thousands of instructions.
struct Came {
    pc: u64,
    ctx: Ctx,
    place: Middle,
    flags: FlagsAt,
    /// [`Origin::low`].
    low: [u32; 2],
    /// How often it has come back, but for the ways back from an interrupt.
    times: u8,
    /// An interrupt has stopped it here since.
    interrupted: bool,
    moves: Moves,
}

impl Came {
    /// So often, and the place gets a unit of its own: then the lookup table leads there, without the runtime. A load in a copy that
    /// the kernel does for programs faults again and again, and behind an instruction that always leaves its unit each way is one here.
    /// An interrupt says nothing of where the next one comes.
    const OFTEN: u8 = 16;

    /// Notes that it comes back.
    fn comes(&mut self) {
        if !core::mem::take(&mut self.interrupted) {
            self.times = self.times.saturating_add(1);
        }
    }

    /// Notes it, for vCPU `number`.
    fn keep(self, places: &mut [Option<Came>], number: usize) {
        let its = (self.pc, self.ctx);
        let old = places[place_of(self.pc)].replace(self);
        if let Some(old) = old.filter(|old| (old.pc, old.ctx) != its) {
            regret::thrown(Bound::Places, Came::name(number, old.pc, old.ctx));
        }
    }

    fn name(number: usize, pc: u64, ctx: Ctx) -> u64 {
        regret::hash(&[number as u64, pc, ctx.0.into()])
    }
}

/// Who has the vCPU come for the code of an address.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asks {
    /// The host, a link, or an `ERET` that the host did by itself.
    Host,
    /// Code that has not found it in its table.
    Code,
    /// The gate of the unit at that address, which was shut.
    Gate,
    /// The runtime, for a unit whose page may be another by now, or none. The ARM system has changed its tables and not told yet, so the
    /// lookup table still leads to that unit, and would for ever.
    Page,
}

/// The code of an address, as units meet or in the middle of one.
enum Start {
    Entry(Found),
    /// What [`came`] says of it.
    Row,
    /// It takes a while, or the vCPU is [called](Host::is_called) in the middle of what does. Interrupts come first.
    Later,
}

/// The same for the frame: an entry is a host address.
enum To {
    Entry(u64),
    Row,
}

/// Where translated code left for.
enum Way {
    /// An ARM address, through this exit if it is one that can be linked.
    To(u64, Option<ExitId>),
    Stop(Stopped),
}

impl<'a> Runtime<'a> {
    #[must_use]
    pub fn new(
        cache: &'a Cache,
        addresses: &'a dyn Addresses,
        plan: &'a Plan,
        number: usize,
    ) -> Runtime<'a> {
        Runtime {
            cache,
            addresses,
            kept: None,
            number,
            frame: Box::new(Frame::RESET),
            words: Box::new([0; PAGE_WORDS]),
            unit: Unit::default(),
            stale: [true; 2],
            seen: None,
            tables: [None; 2],
            dropped: 0,
            asks: Asks::Host,
            interrupted: false,
            steps: false,
            has_points: false,
            breaks: [None; BREAKPOINTS],
            told_breaks: [None; BREAKPOINTS],
            undone: false,
            stepped: None,
            gets_code: None,
            room_since: None,
            tried: None,
            asked: None,
            float_traps: 0,
            exits: Exits::new(plan),
            slots: Slots::NONE,
            // An array would be made on the stack first, and stay a part of the frame that all else runs on.
            traps: Traps((0..Traps::PLACES).map(|_| Trapped::default()).collect()),
            places: (0..PLACES).map(|_| None).collect(),
            tagged: Vec::new(),
            ends: Box::new(Words::NONE),
            splits: Box::new(Words::NONE),
            known: Box::new(Known {
                page: None,
                is_any: false,
                ways: [Words::NONE; 2],
            }),
        }
    }

    /// Takes units from the translation file, and gives it the new ones.
    #[must_use]
    pub fn keeping(mut self, kept: &'a Kept<'a>) -> Runtime<'a> {
        self.kept = Some(kept);
        self
    }

    /// How often the CPU left a floating-point instruction to [`Translate::operate`]. Each time costs
    /// hundreds of instructions, so a program that does it in a loop needs other code.
    #[must_use]
    pub const fn float_traps(&self) -> u64 {
        self.float_traps
    }

    /// Runs from `vcpu.cpu.pc` until the host lets the vCPU leave. All ARM registers are in `vcpu`
    /// before and after.
    pub fn run(
        &mut self,
        vcpu: &mut Vcpu,
        host: &mut impl Host,
        translator: &mut impl Translate,
    ) -> Stopped {
        let mut way = Way::To(vcpu.cpu.pc, None);
        let stopped = loop {
            way = match way {
                Way::To(pc, exit) => {
                    let pc = host.target(vcpu, pc);
                    vcpu.cpu.pc = pc;
                    if self.interrupted {
                        self.interrupted = false;
                        after(host.interrupted(vcpu), pc)
                    } else {
                        self.go(vcpu, host, translator, exit)
                    }
                }
                Way::Stop(stopped) => break stopped,
            };
        };
        self.stale = [true; 2];
        self.seen = None;
        self.tables = [None; 2];
        self.cache.away(self.number);
        stopped
    }

    /// Runs from `pc` until translated code goes to an address it does not know the code of.
    fn go(
        &mut self,
        vcpu: &mut Vcpu,
        host: &mut impl Host,
        translator: &mut impl Translate,
        mut exit: Option<ExitId>,
    ) -> Way {
        let pc = vcpu.cpu.pc;
        (self.steps, self.has_points) = (false, false);
        if vcpu.private.ctx.0 & (Ctx::SINGLE_STEP.0 | Ctx::POINTS.0) != 0
            && let Some(exception) = self.debugged(vcpu, host)
        {
            return after(host.exception(vcpu, exception), pc);
        }
        if !pc.is_multiple_of(4) {
            return after(host.exception(vcpu, Exception::Misaligned), pc);
        }
        // An exit's number means nothing after a `quiet`.
        let space = host.space(vcpu);
        if self.settle(space) {
            exit = None;
        }
        let ctx = ctx(vcpu);
        while !self.has_table(ctx) {
            if let Some(next) = host.breathe(vcpu) {
                return after(next, pc);
            }
        }
        let asks = core::mem::replace(&mut self.asks, Asks::Host);
        // It may go on in the middle of what one unit has already.
        let returns = exit.is_none() && asks == Asks::Host && !self.is_debugged();
        let mut tries = 0;
        let (to, table) = loop {
            // Translated code would go there without asking, so the way back from a system call or an exception takes no walk and
            // no copy either. An exit is to be linked, which needs the unit. And behind a gate that was shut there is another.
            // What the table has may be another program's, which had the address last: then the vCPU goes past its gate to its own.
            if exit.is_none()
                && !matches!(asks, Asks::Gate | Asks::Page)
                && let Some(table) = self.table(ctx)
                // SAFETY: the vCPU is not away, and goes there before it is quiet again.
                && let Some(found) = unsafe { self.cache.follow_in(self.number, table, pc) }
            {
                break (To::Entry(found.host), table);
            }
            if returns
                && let Some(table) = self.table(ctx)
                && self.again(&vcpu.cpu, ctx)
            {
                break (To::Row, table);
            }
            let start = match self.code(vcpu, host, translator, returns, &mut exit) {
                Ok(Ok(start)) => start,
                Ok(Err(fault)) => {
                    return after(host.exception(vcpu, Exception::Fetch(fault)), pc);
                }
                Err(stopped) => return Way::Stop(stopped),
            };
            if matches!(start, Start::Later) {
                let next = host.breathe(vcpu).unwrap_or(Next::Resume);
                return after(next, pc);
            }
            // Asked for again, as making room for the code lets go of it.
            if let Some(table) = self.table(ctx) {
                let found = match start {
                    Start::Entry(found) => found,
                    Start::Row => break (To::Row, table),
                    Start::Later => unreachable!("it has breathed"),
                };
                // Translated code gets there by itself next time. The cache refuses what another vCPU has just dropped.
                match exit {
                    Some(exit) => self.cache.link(exit, found),
                    None => self.cache.enter(table, found),
                };
                break (To::Entry(found.host), table);
            }
            if tries == TRIES {
                return Way::Stop(Stopped::NoRoom);
            }
            tries += 1;
            exit = None;
            let moment = self.cache.drop_table(ctx);
            self.wait_for(moment, vcpu, host);
        };
        let el1 = ctx.has(Ctx::EL1);
        if el1 {
            let to = &mut vcpu.private;
            (to.lookup, to.lookup_mask) = (table.at, table.mask);
        } else {
            let to = &mut vcpu.shown;
            (to.lookup, to.lookup_mask) = (table.at, table.mask);
            (to.second, to.second_mask) = (table.second, table.second_mask);
        }
        let (frame, cpu) = (&mut *self.frame, &mut vcpu.cpu);
        if cpu.exclusive_address(self.exits.plan.wide).is_some() {
            // The unit may begin between a load-exclusive and its store, and knows nothing of that.
            cpu.come_between();
        }
        match to {
            To::Entry(host) => registers::enter(frame, cpu, &self.exits.between, host),
            To::Row => {
                let Some(came) = came(&mut self.places, pc, ctx) else {
                    unreachable!("a row that nobody knows");
                };
                registers::enter_row(frame, cpu, &came.moves, came.flags, came.place.start);
                if cfg!(debug_assertions) {
                    // The code there may count on places that the code before it fills, and the runtime has filled all.
                    self.slots.note(cpu);
                }
            }
        }
        // It may have got a mark since it settled, for a run as that is now. A unit that went meanwhile may lead to the gate of a page that has left
        // that run since, and as the mark opens that gate nobody may return to such a unit. The next time it settles as well.
        if (self.seen).is_none_or(|(moment, _)| moment != self.cache.now()) {
            self.stale = [true; 2];
        }
        // Before the vCPU runs anything: `jump` goes by `ready` alone, and may be asked before the runtime has settled
        // in this level again.
        for (ready, stale) in vcpu.private.ready.iter_mut().zip(&mut self.stale) {
            if core::mem::take(stale) {
                *ready = Ready::NOT;
            }
        }
        let ready = &mut vcpu.private.ready[usize::from(el1)];
        if ready.ctx != ctx || ready.returns == 0 {
            // Code of another context is on it.
            let returns = host.empty_returns(el1);
            *ready = Ready { ctx, returns };
        }
        self.frame.gpr[usize::from(RETURNS)] = ready.returns;
        if self.steps {
            self.begin_step(vcpu, host);
        }
        let way = self.inside(vcpu, host, translator);
        if self.steps {
            self.end_step(vcpu, host, &way);
        }
        way
    }

    /// What a debugger wants of a vCPU before it goes on: the exception that it is to have, if one comes first.
    #[cold]
    #[inline(never)]
    fn debugged(&mut self, vcpu: &mut Vcpu, host: &mut impl Host) -> Option<Exception> {
        let pc = vcpu.cpu.pc;
        if let Some(to_step) = host.to_step(vcpu) {
            if !to_step {
                let stepped = self.stepped.take().filter(|&(to, _)| to == pc);
                return Some(Exception::Stepped(stepped.map(|(_, word)| word)));
            }
            self.steps = true;
        }
        if vcpu.private.ctx.has(Ctx::POINTS) {
            let breaks = host.breakpoints(vcpu);
            let is_new = |pc: &Option<u64>| pc.is_some() && !self.told_breaks.contains(pc);
            if breaks.iter().any(is_new) {
                self.cache.break_at(self.number, breaks);
                self.told_breaks = breaks;
            }
            self.breaks = breaks;
            if breaks.contains(&Some(pc)) {
                return Some(Exception::Breakpoint);
            }
            self.has_points = true;
        }
        None
    }

    /// Whether the vCPU has to come back to the runtime for what other vCPUs do by themselves.
    const fn is_debugged(&self) -> bool {
        self.steps || self.has_points
    }

    /// Before the one instruction of a unit that is made for a step.
    #[cold]
    fn begin_step(&mut self, vcpu: &Vcpu, host: &mut impl Host) {
        let origin = self.origin(self.frame.rip);
        let word = origin.and_then(|origin| host.word(vcpu, origin.key.frame));
        self.stepped = word.map(|word| (vcpu.cpu.pc, word));
        self.undone = false;
    }

    /// Behind it, if it is done: it may have to be done once more.
    #[cold]
    fn end_step(&mut self, vcpu: &mut Vcpu, host: &mut impl Host, way: &Way) {
        let stepped = self.stepped.take();
        if let Way::To(to, _) = *way
            && !self.undone
            // An exception that it had leads out of the steps, and has said by itself whether it was done.
            && host.to_step(vcpu).is_some()
        {
            host.has_stepped(vcpu);
            self.stepped = stepped.map(|(_, word)| (to, word));
        }
    }

    /// The way back to an instruction that isn't done.
    fn anew(&mut self, pc: u64) -> Way {
        self.undone = true;
        Way::To(pc, None)
    }

    /// Lets go of everything dropped, if anything was since the last time, and of the last program's code if the space changed. True
    /// if so: nothing taken from the cache before means anything now.
    fn settle(&mut self, space: SpaceId) -> bool {
        let now = (self.cache.now(), space);
        if self.seen == Some(now) {
            return false;
        }
        if self.seen.is_some_and(|(moment, _)| moment == now.0) {
            // Nothing was dropped, so there is nothing to let go of. EL1's return stack is as good as before, and EL0's is of a
            // program that this vCPU has left.
            self.stale[0] = true;
            self.seen = Some(now);
            return true;
        }
        self.stale = [true; 2];
        self.cache.quiet(self.number);
        // Most drops leave the tables alone, and asking for them takes the cache's lock.
        let dropped = self.cache.tables_dropped();
        if self.dropped != dropped {
            self.tables = [None; 2];
            self.dropped = dropped;
        }
        self.seen = Some(now);
        true
    }

    /// Whether the lookup table of a context is there, or there is no memory for it now. If not, a part of it was made.
    fn has_table(&mut self, ctx: Ctx) -> bool {
        let last = &mut self.tables[usize::from(ctx.has(Ctx::EL1))];
        if last.is_some_and(|table| table.ctx() == ctx) {
            return true;
        }
        match self.cache.begin_table(ctx) {
            Lookups::There(table) => *last = Some(table),
            Lookups::Unfinished => return false,
            Lookups::Full => {}
        }
        true
    }

    /// The lookup table of a context.
    fn table(&mut self, ctx: Ctx) -> Option<Table> {
        let last = &mut self.tables[usize::from(ctx.has(Ctx::EL1))];
        if last.is_none_or(|table| table.ctx() != ctx) {
            *last = self.cache.table(ctx);
        }
        *last
    }

    /// Finds the code of `vcpu.cpu.pc`, or has it made. `exit` is forgotten if that took a `quiet`.
    ///
    /// The vCPU `returns` if no code went there. Then it was mostly stopped there by an interrupt or a fault, which can be
    /// at any instruction, and what follows is in some unit already. It goes on in the middle of that if it can. If not, nobody
    /// keeps what it gets, as the place is another one each time.
    fn code(
        &mut self,
        vcpu: &Vcpu,
        host: &mut impl Host,
        translator: &mut impl Translate,
        returns: bool,
        exit: &mut Option<ExitId>,
    ) -> Result<Result<Start, Fault>, Stopped> {
        /// So often it finds its page changed again. Then the vCPU takes the interrupts that came, and asks anew.
        const LATE: u32 = 8;
        let again = self.tried.take_if(|(pc, _)| *pc == vcpu.cpu.pc);
        let mut tried = again.map(|(_, tried)| tried).unwrap_or_default();
        let mut late = 0;
        (self.gets_code, self.room_since) = (None, None);
        // What came too late, as somebody wrote to its page meanwhile, which a program does for as long as it likes if it makes code beside
        // code that others run. Mostly the unit's own words are the same, and then it fits: to look takes far less time than to translate,
        // so there are fewer writes meanwhile.
        let mut made_late = None;
        loop {
            if late == LATE {
                self.has_code();
                return Ok(Ok(Start::Later));
            }
            let since = self.cache.now();
            let page = match host.code_page(vcpu, vcpu.cpu.pc) {
                Ok(page) => page,
                Err(fault) => return Ok(Err(fault)),
            };
            let offset = vcpu.cpu.pc % (page.words as u64 * 4);
            let (va_page, word) = (vcpu.cpu.pc - offset, (offset / 4) as u32);
            let frame = cache::frame(page.frame, page.words);
            let key = Key {
                frame,
                va_page,
                ctx: ctx(vcpu),
            };
            let (cache, number) = (self.cache, self.number);
            let is_called = Cell::new(false);
            let not_found = || is_called.get().then_some(Start::Later);
            let find = |host: &mut _| {
                let found = cache.find_by(
                    number,
                    &key,
                    word,
                    since,
                    &mut Tables::new(host, &is_called),
                );
                found.map(Start::Entry).or_else(not_found)
            };
            let (places, exits) = (&mut self.places, &self.exits);
            let known = came(places, vcpu.cpu.pc, key.ctx);
            let (times, interrupted) =
                known.map_or((0, false), |came| (came.times, came.interrupted));
            let mut find_first = |host: &mut _| {
                if !returns || times >= Came::OFTEN {
                    return find(host);
                }
                // However often it comes back from interrupts, the place gets no unit of its own: in a loop that would have the loop as
                // well, entered where it has registers in other places and flags that nobody stores, and the vCPU would stay in it.
                let near = match cache.find_back(
                    number,
                    &key,
                    word,
                    since,
                    &mut Tables::new(host, &is_called),
                ) {
                    Some(WayBack::Entry(found)) => return Some(Start::Entry(found)),
                    Some(WayBack::Near(near)) => near,
                    None => return not_found(),
                };
                // SAFETY: this vCPU asks nobody and waits for nobody in between, so it is not quiet.
                let (place, row) = unsafe { cache.row_near(&near, word) }?;
                let (pc, ctx) = (vcpu.cpu.pc, key.ctx);
                let mut new = Came {
                    pc,
                    ctx,
                    place,
                    flags: row.row.flags,
                    low: row.low,
                    times,
                    interrupted,
                    moves: exits.moves(&row),
                };
                new.comes();
                new.keep(places, number);
                let may = registers::may_go_on(&vcpu.cpu, row.row.flags, row.low)
                    && (!exits.plan.wide || have_been_asked(&vcpu.cpu, ctx.has(Ctx::EL1)));
                may.then_some(Start::Row)
            };
            if let Some(found) = find_first(host) {
                if !key.ctx.has(Ctx::EL1) {
                    cache.give_back_taken(number, &mut Tables::new(host, &is_called));
                }
                return Ok(Ok(found));
            }
            // A change after the walk is one after `since` as well, so `place` refuses what is made of
            // the wrong words.
            if let Err(fault) = host.copy_code(vcpu, &page, &mut self.words) {
                return Ok(Err(fault));
            }
            let words = &self.words[..page.words];
            if self.cache.compare(frame, since, words)
                && let Some(found) = find_first(host)
            {
                return Ok(Ok(found));
            }
            // The translation file may have it, or it is translated, which takes tens of microseconds, and there may be no room for it.
            self.gets_code.get_or_insert_with(locks::clock);
            // Nothing that follows can do with less than it asks for. After so many times an eighth of the notes has gone, which is
            // more than one unit takes.
            if tried.gave < 8 && self.kept.is_some_and(|kept| !kept.has_room()) {
                tried.gave += 1;
                *exit = None;
                let moment = self.cache.give_back(&mut || host.is_called());
                if !self.waits_for(moment, vcpu, host) {
                    self.tried = Some((vcpu.cpu.pc, tried));
                    self.has_code();
                    return Ok(Ok(Start::Later));
                }
                self.cache.free();
                continue;
            }
            // Nothing in the file is for a debugger, for which units end elsewhere.
            let kept = self.kept.filter(|_| !self.is_debugged()).map(|kept| {
                let digest = || {
                    let known = self.cache.digest(&key);
                    known.unwrap_or_else(|| {
                        let since = regret::now();
                        let digest = PageDigest::of(words);
                        let name = regret::hash(&[key.frame]);
                        regret::needed(Bound::Digests, name).took(since);
                        digest
                    })
                };
                (kept, host.part(Part::Find, digest))
            });
            let place = |unit: &Image| {
                let (cache, addresses) = (self.cache, self.addresses);
                let digest = kept.map(|(_, digest)| digest);
                cache.place(key, since, digest, unit, addresses)?;
                Ok(unit.entry(word).is_some())
            };
            let is_new = kept.is_some() && self.cache.is_new(&key);
            // What a program writes itself is other code in each start, so a look in the file finds nothing, and nobody would find what is added.
            let is_written = self.cache.is_written(frame);
            // Those of the file are larger than what is translated now, and there may be too little room for one.
            let served = kept.filter(|_| tried.tries < TRIES && !is_written);
            let ends = &mut *self.ends;
            *ends = Words::NONE;
            let again = made_late
                .take()
                .filter(|(its, made): &(Key, Image)| *its == key && made.is_of(words));
            let again = again.map(|(_, made)| made);
            let mut unit = again.or_else(|| {
                let (kept, digest) = served?;
                host.part(Part::Find, || {
                    kept.unit_or_known(digest, key.ctx, word, words, ends)
                })
            });
            // Whether that has said where units can be entered.
            let has_ends = served.is_some() && unit.is_none();
            let placed = unit
                .as_ref()
                .map(|unit| host.part(Part::Place, || place(unit)));
            let placed = match placed {
                // What the file has wrong is translated again.
                None | Some(Err(PlaceError::OutOfReach)) => {
                    let since = regret::now();
                    clear(&mut self.unit);
                    let mut peek = Peeks {
                        host,
                        vcpu,
                        va_page,
                    };
                    self.cache.tagged(frame, &mut self.tagged);
                    let before = word.checked_sub(1).map(|before| words[before as usize]);
                    let goes_on = before.is_some_and(|before| translator.goes_on(before, key.ctx));
                    match kept {
                        Some(_) if has_ends => {}
                        Some((kept, digest)) if !is_written => {
                            kept.known(digest, key.ctx, &mut self.ends);
                        }
                        _ => self.cache.known(&key, &mut self.ends),
                    }
                    *self.splits = Words::NONE;
                    self.cache.splits(frame, &mut self.splits);
                    self.cache.breaks(&key, &mut self.splits);
                    if self.steps {
                        // A branch to itself leaves as well.
                        self.splits.add(word);
                    }
                    let is_copy = returns && *self.ends != Words::NONE && goes_on;
                    // While these were done by hand, units began behind them. Now nobody comes there but over the code in front.
                    for &tagged in &self.tagged {
                        self.ends.remove(u32::from(tagged) + 1);
                    }
                    if returns && goes_on {
                        // A loop in it would be entered in the middle, with the flags saved there in each round, and the vCPU would stay
                        // in it. So it leaves for the unit of that loop, which others may have already.
                        self.ends.add_all_before(word);
                    }
                    let known = &mut self.known;
                    let hints = Hints {
                        tagged: &self.tagged,
                        ends: &self.ends,
                        splits: &self.splits,
                        // The units of another translator, or of an older one, aren't there any more, but what was learned with them is.
                        ways: kept
                            .and_then(|(kept, digest)| known.ways(kept, (digest, key.ctx), words)),
                    };
                    let unit = &mut self.unit;
                    if !translator.translate(words, word, key.ctx, &hints, &mut peek, unit) {
                        return Err(Stopped::NoRoom);
                    }
                    if !self.unit.entries.iter().any(|entry| entry.word == word) {
                        return Err(Stopped::Unit(None));
                    }
                    let made = host.part(Part::Place, || Image::new(&self.unit, words));
                    let made = made.map_err(Stopped::Malformed)?;
                    let took = regret::now().wrapping_sub(since);
                    let placed = host.part(Part::Place, || place(&made));
                    // Where it had no room, or came too late, it is wanted again.
                    if placed != Err(PlaceError::OutOfReach)
                        && !is_copy
                        && let Some((kept, digest)) = served
                    {
                        host.part(Part::Keep, || {
                            let was_at_hand = kept.add(digest, key.ctx, word, &made);
                            was_at_hand.cost(took);
                        });
                    }
                    // A breakpoint that is new changes no word, but where units end.
                    if placed == Err(PlaceError::Overtaken) && !self.has_points {
                        made_late = Some((key, made));
                    }
                    placed
                }
                Some(placed) => {
                    if placed == Err(PlaceError::Overtaken) {
                        made_late = unit.take().map(|unit| (key, unit));
                    }
                    placed
                }
            };
            match placed {
                Ok(true) => {
                    if let Some(found) = find(host) {
                        if is_new && let Some((kept, digest)) = kept {
                            self.place_all(
                                host,
                                (key, since),
                                kept,
                                (digest, words),
                                unit.as_ref(),
                            );
                            if self.place_regions(vcpu, host, &key, kept, digest) {
                                // The way here may be another one now, and so may what was found.
                                *exit = None;
                                continue;
                            }
                        }
                        self.has_code();
                        return Ok(Ok(found));
                    }
                    // Another vCPU has dropped it already.
                    late += 1;
                }
                Ok(false) => return Err(Stopped::Unit(None)),
                Err(PlaceError::Overtaken) => late += 1,
                Err(PlaceError::Later) => return Ok(Ok(Start::Later)),
                Err(PlaceError::Full(len)) if tried.tries < 2 * TRIES => {
                    *exit = None;
                    if self.makes_room(&key, (len, tried), vcpu, host) {
                        tried.tries += 1;
                    } else {
                        tried.stopped += 1;
                        self.tried = Some((vcpu.cpu.pc, tried));
                        self.has_code();
                        return Ok(Ok(Start::Later));
                    }
                }
                Err(PlaceError::Full(_)) => return Err(Stopped::NoRoom),
                Err(error) => return Err(Stopped::Unit(Some(error))),
            }
        }
    }

    /// Whether the vCPU may go on at a known place without a walk.
    fn again(&mut self, cpu: &Cpu, ctx: Ctx) -> bool {
        let Some(came) = came(&mut self.places, cpu.pc, ctx) else {
            regret::needed(Bound::Places, Came::name(self.number, cpu.pc, ctx)).cost(0);
            return false;
        };
        // SAFETY: it goes there now, or not at all.
        if came.times >= Came::OFTEN || !unsafe { self.cache.again(self.number, &came.place) } {
            return false;
        }
        came.comes();
        let may = registers::may_go_on(cpu, came.flags, came.low);
        may && (!self.exits.plan.wide || have_been_asked(cpu, ctx.has(Ctx::EL1)))
    }

    /// Notes where the vCPU was stopped by an interrupt or a fault, as it will mostly come back there.
    fn stopped(&mut self, origin: &Origin, moves: &Moves, interrupted: bool) {
        if self.is_debugged() {
            return;
        }
        // SAFETY: the vCPU has just left the unit, and is not away.
        let Some(place) = (unsafe { self.cache.left_at(origin) }) else {
            return;
        };
        let (pc, ctx) = (origin.pc, origin.key.ctx);
        let known = came(&mut self.places, pc, ctx);
        let times = known.as_ref().map_or(0, |came| came.times);
        if let Some(known) = known.filter(|came| came.place == place) {
            known.interrupted = interrupted;
            return;
        }
        let new = Came {
            pc,
            ctx,
            place,
            flags: origin.row.flags,
            low: origin.low,
            times,
            interrupted,
            moves: moves.clone(),
        };
        new.keep(&mut self.places, self.number);
    }

    /// Has all the units of a page at once that this start made for it elsewhere, or before the page's had to go. One by one,
    /// each would cost its first jump a walk, a copy of the page and a search. They are linked to one another as well.
    fn place_all(
        &self,
        host: &mut impl Host,
        (key, since): (Key, Moment),
        kept: &Kept<'_>,
        (digest, words): (PageDigest, &[u32]),
        placed: Option<&Image>,
    ) {
        let mut all = host.part(Part::Find, || kept.all(digest, key.ctx, placed));
        let mut are_there = false;
        loop {
            let units = host.part(Part::Find, || all.some(words));
            if units.is_empty() {
                break;
            }
            are_there = true;
            let place = || self.cache.place_more(key, since, &units, self.addresses);
            if !host.part(Part::Place, place) {
                return;
            }
        }
        // It takes the cache's lock for long.
        if are_there {
            host.part(Part::Place, || self.cache.link_page(&key));
        }
    }

    /// Has the units of several pages that this start or an earlier one made with this page, if the others are there too. Whether
    /// there was one to look at.
    fn place_regions(
        &self,
        vcpu: &Vcpu,
        host: &mut impl Host,
        key: &Key,
        kept: &Kept<'_>,
        digest: PageDigest,
    ) -> bool {
        let regions = host.part(Part::Find, || kept.regions(digest, key.ctx));
        if regions.is_empty() {
            return false;
        }
        let (mut words, mut one) = (Vec::new(), Box::new([0; PAGE_WORDS]));
        for (pages, image) in &regions {
            let here = pages.iter().filter(|(_, its)| *its == digest);
            for (by, _) in here {
                let since = self.cache.now();
                let first = key.va_page.wrapping_sub(by.cast_unsigned());
                words.clear();
                let mut page_at = |&(by, its): &(i64, PageDigest)| {
                    let va_page = first.wrapping_add_signed(by);
                    let page = host.code_page(vcpu, va_page).ok()?;
                    let key = Key {
                        frame: cache::frame(page.frame, page.words),
                        va_page,
                        ctx: key.ctx,
                    };
                    // It says no more than where to look, but most that are others end here.
                    if self.cache.digest(&key) != Some(its) {
                        return None;
                    }
                    host.copy_code(vcpu, &page, &mut one).ok()?;
                    words.extend_from_slice(&one[..page.words]);
                    Some(key)
                };
                let keys: Option<Vec<Key>> = pages.iter().map(&mut page_at).collect();
                if let Some(keys) = keys
                    && image.is_of(&words)
                {
                    // It is there to be faster, and refused if one of its pages has just gone or there is much to free first.
                    let _ = self.cache.place_region(&keys, since, image, self.addresses);
                }
            }
        }
        true
    }

    /// It goes on now, after it has got some.
    #[inline(never)]
    fn has_code(&self) {
        if let Some(since) = self.gets_code {
            self.cache.took(Took::Code, since);
        }
    }

    /// See [`Cache::make_room`]. False: the vCPU was called meanwhile, and what is missing goes when it asks again. After some times it does it
    /// all, or one that is called each time might never have enough in one piece. By itself, as the frame of who calls this is the largest
    /// of all.
    #[cold]
    #[inline(never)]
    fn makes_room(
        &mut self,
        key: &Key,
        (len, tried): (u32, Tried),
        vcpu: &Vcpu,
        host: &mut impl Host,
    ) -> bool {
        let since = *self.room_since.get_or_insert_with(locks::clock);
        let may_stop = tried.stopped < STOPS;
        let is_little = len == 0 && tried.tries < STOPS;
        let is_called = &mut || {
            if may_stop {
                host.is_called()
            } else {
                is_little
            }
        };
        let moment = (self.cache).make_room(key, len, tried.tries, is_called);
        let is_done = if may_stop {
            self.waits_for(moment, vcpu, host)
        } else {
            self.wait_for(moment, vcpu, host);
            true
        };
        self.cache.took(Took::Room, since);
        is_done
    }

    /// Waits until the memory of what was dropped at `moment` can be used again.
    fn wait_for(&mut self, moment: Moment, vcpu: &Vcpu, host: &mut impl Host) {
        self.wait_unless(moment, vcpu, host, |_| false);
    }

    /// The same, but no longer than until the vCPU is called. False: it is, however far the wait came. All others were asked to let go, so it
    /// passes meanwhile.
    fn waits_for(&mut self, moment: Moment, vcpu: &Vcpu, host: &mut impl Host) -> bool {
        self.wait_unless(moment, vcpu, host, Host::is_called);
        !host.is_called()
    }

    fn wait_unless<H: Host>(
        &mut self,
        moment: Moment,
        vcpu: &Vcpu,
        host: &mut H,
        mut stops: impl FnMut(&mut H) -> bool,
    ) {
        self.settle(host.space(vcpu));
        // Once is enough, if this one comes back to its wait.
        if self.asked.replace(moment) != Some(moment) {
            host.call_others();
        }
        while !self.cache.passed(moment) {
            // Another vCPU may be waiting for this one, for what it dropped a little later. It need not
            // wait until this one is done waiting.
            self.cache.quiet(self.number);
            if stops(host) {
                break;
            }
            self.cache.pause();
        }
        // More may have gone since `settle`: from the return stacks, and the tables.
        self.stale = [true; 2];
        self.tables = [None; 2];
    }

    /// Enters the frame, and does what units ask for as long as they go on where they were.
    fn inside(
        &mut self,
        vcpu: &mut Vcpu,
        host: &mut impl Host,
        translator: &mut impl Translate,
    ) -> Way {
        loop {
            if self.interrupted {
                self.frame.eflags |= Frame::TRAP;
            }
            if self.is_debugged() {
                self.frame.eflags |= Frame::ALONE;
            }
            if cfg!(debug_assertions) {
                let origin = self.origin(self.frame.rip);
                assert!(self.interrupted || origin.is_some(), "no unit is entered");
                if let Some(origin) = origin {
                    let (slots, frame) = (&self.slots, &self.frame);
                    slots.spoil(&mut vcpu.cpu, frame, self.exits.plan, &origin);
                }
            }
            // SAFETY: `go` made the frame for an entry of a unit just found, and set the table and `rsp`.
            // After that only what a stub or a fault was to change did, and this vCPU has not been quiet.
            let left = unsafe { host.enter(vcpu, &mut self.frame) };
            if cfg!(debug_assertions) {
                self.slots.note(&vcpu.cpu);
            }
            // Of the level that it is at now: the host may have gone from one to the other.
            let level = usize::from(vcpu.private.ctx.has(Ctx::EL1));
            vcpu.private.ready[level].returns = self.frame.gpr[usize::from(RETURNS)];
            let rip = self.frame.rip;
            let way = match left {
                Left::Stub(Stub::Site) => {
                    let (pc, site) = (self.frame.gpr[0], SiteId(rip));
                    // One with a tag, or that isn't aligned, goes another way each time.
                    let guess = || self.cache.guess(site, pc, self.addresses);
                    let exit = (host.target(vcpu, pc) == pc).then(guess).flatten();
                    let found = match exit {
                        // SAFETY: the vCPU left the unit that it is of just now.
                        Some(exit) => unsafe { self.cache.follow(self.number, exit) }
                            .and_then(|(_, found)| found)
                            .filter(|_| !self.interrupted && !self.stops_at(pc)),
                        None => self.jump(vcpu, host, pc),
                    };
                    if let Some(found) = found {
                        self.go_straight(found);
                        None
                    } else {
                        self.asks = Asks::Code;
                        self.store_between(vcpu);
                        Some(Way::To(pc, exit))
                    }
                }
                Left::Back | Left::Stub(Stub::Lookup | Stub::Walk) => {
                    let pc = self.frame.gpr[0];
                    let shut = left == Left::Stub(Stub::Walk);
                    let known = (!shut).then(|| self.jump(vcpu, host, pc));
                    vcpu.cpu.seconds = SECONDS;
                    if let Some(found) = known.flatten() {
                        self.go_straight(found);
                        None
                    } else {
                        self.asks = match left {
                            Left::Back => Asks::Host,
                            _ if shut => Asks::Gate,
                            _ => Asks::Code,
                        };
                        self.store_between(vcpu);
                        Some(Way::To(pc, None))
                    }
                }
                Left::Stub(Stub::Link) => {
                    let exit = ExitId(rip);
                    // SAFETY: the vCPU left by it just now.
                    let Some((pc, found)) = (unsafe { self.cache.follow(self.number, exit) })
                    else {
                        return Way::Stop(Stopped::Lost(rip));
                    };
                    if let Some(found) = found
                        && !self.interrupted
                        && !self.stops_at(pc)
                    {
                        self.go_straight(found);
                        None
                    } else {
                        self.store_between(vcpu);
                        Some(Way::To(pc, Some(exit)))
                    }
                }
                Left::Stub(stub) => {
                    // The call is in the instruction's row; what follows it may not be.
                    let Some(mut at) = self.exit(rip.wrapping_sub(1)) else {
                        return Way::Stop(Stopped::Lost(rip));
                    };
                    self.take(vcpu, &at.origin, &at.moves);
                    if let Some(behind) = stub.behind() {
                        self.frame.rip = rip.wrapping_add(behind);
                    }
                    let way = self.stub(vcpu, host, translator, stub, &mut at);
                    let quick = at.origin.region.is_none();
                    assert!(quick || way.is_some(), "a region has a stub that returns");
                    self.exits.keep(at);
                    way
                }
                Left::Fault(access) => {
                    let Some(mut at) = self.exit(rip) else {
                        return Way::Stop(Stopped::Lost(rip));
                    };
                    self.take(vcpu, &at.origin, &at.moves);
                    let explains = |vcpu: &Vcpu, word| {
                        let reach = translator.reach(vcpu, word);
                        reach
                            .is_some_and(|reach| access.is_none_or(|access| reach.explains(access)))
                    };
                    let word = match self.word(vcpu, host, &mut at, explains) {
                        Ok(word) => word,
                        Err(way) => return way,
                    };
                    let origin = &at.origin;
                    let reach = translator.reach(vcpu, word);
                    // Some that are done as one begin with an instruction that accesses nothing. If the guest is to hear of the
                    // fault, or it is a device's, they go one by one from now on, and the one it belongs to has it.
                    let is_anothers = reach.is_none() && origin.row.len > 1;
                    let is_hinted = |Access { va, .. }| host.peek(vcpu, va, &mut [0]);
                    if is_anothers
                        && !access.is_some_and(is_hinted)
                        && self.is_outdated(origin, true)
                    {
                        return self.anew(origin.pc);
                    }
                    let mut tag = false;
                    let answer = if let Some(access) = access {
                        let Access { va, write } = as_arm_has_it(access, reach);
                        host.data_fault(vcpu, word, va, write)
                    } else {
                        let Some(reach) = reach else {
                            return Way::Stop(Stopped::Lost(rip));
                        };
                        tag = is_tagged(vcpu, reach) || is_moved(vcpu, reach);
                        // What the unit has added to the address, by whose rights the access has.
                        let added = self.exits.plan.wide.then(|| {
                            if reach.user {
                                wide::EL0
                            } else {
                                self.frame.gpr[usize::from(ADDED)]
                            }
                        });
                        without_address(vcpu, host, (word, reach), added)
                    };
                    let way = match answer {
                        // The registers have gone to places where a region has something else.
                        AfterFault::Next(Next::Resume) if origin.region.is_some() => {
                            Some(self.anew(origin.pc))
                        }
                        AfterFault::Next(Next::Resume) => {
                            self.frame.rip = origin.mended(rip);
                            None
                        }
                        AfterFault::Next(next) => {
                            self.stopped(origin, &at.moves, false);
                            onwards(next)
                        }
                        AfterFault::ByHand if is_anothers && self.is_outdated(origin, true) => {
                            Some(self.anew(origin.pc))
                        }
                        AfterFault::ByHand => by_hand(vcpu, host, translator, 0, word)
                            .or_else(|| self.met(tag, origin))
                            .or_else(|| self.past(vcpu, &mut at)),
                    };
                    self.exits.keep(at);
                    way
                }
                Left::Float => {
                    let Some(origin) = self.origin(rip) else {
                        return Way::Stop(Stopped::Lost(rip));
                    };
                    let Some(word) = origin.instruction else {
                        return Way::Stop(Stopped::Lost(rip));
                    };
                    self.take(vcpu, &origin, &self.exits.moves(&origin));
                    self.float_traps += 1;
                    if self.traps.again(origin.pc, word) && translator.learns(word) {
                        self.is_outdated(&origin, true);
                        // A product of matrices has sixty such instructions in a row, and each would have the unit made once more.
                        for (pc, word) in self.traps.beside(origin.pc) {
                            if translator.learns(word) {
                                let near = Origin {
                                    pc,
                                    ..origin.clone()
                                };
                                self.cache.met_unknown(&near);
                            }
                        }
                    }
                    translator.operate(0, &mut vcpu.cpu, word);
                    // Not behind it in the same unit: the code there may count on it that this did not trap,
                    // and so that none of its registers was a NaN. A new unit knows nothing of them.
                    Some(Way::To(origin.pc.wrapping_add(4), None))
                }
                Left::Interrupted => match self.origin(rip) {
                    // Rule 2: nothing of the instruction has been done that cannot be done again. A row
                    // may begin behind something that has, with a `commit` of 0.
                    Some(origin) if rip - origin.start < origin.row.commit.into() => {
                        self.interrupted = false;
                        let moves = self.exits.moves(&origin);
                        self.take(vcpu, &origin, &moves);
                        self.stopped(&origin, &moves, true);
                        self.undone = true;
                        Some(after(host.interrupted(vcpu), origin.pc))
                    }
                    // Inside an instruction, or in the stub of an exit: go on step by step.
                    _ => {
                        self.interrupted = true;
                        None
                    }
                },
            };
            if let Some(way) = way {
                return way;
            }
        }
    }

    /// The code of an address that a unit jumped to and that was not in the lookup table, if the vCPU can go there
    /// with its registers where they are: it is still where the runtime last was, and nobody has to walk.
    fn jump(&mut self, vcpu: &mut Vcpu, host: &mut impl Host, pc: u64) -> Option<Found> {
        let (pc, ctx, space) = (host.target(vcpu, pc), ctx(vcpu), host.space(vcpu));
        let el1 = ctx.has(Ctx::EL1);
        let level = usize::from(el1);
        // Where the vCPU does one instruction and comes back, only the runtime goes. And with points it has to have been there first.
        let is_first = ctx.has(Ctx::POINTS) && !self.has_points;
        let asks = ctx.has(Ctx::SINGLE_STEP) || is_first || self.stops_at(pc);
        if self.interrupted || asks || !pc.is_multiple_of(4) {
            return None;
        }
        let table = self.tables[level]?;
        let at = [vcpu.shown.lookup, vcpu.private.lookup][level];
        if table.ctx() != ctx || table.at != at {
            return None;
        }
        let (_, seen) = self.seen.as_mut()?;
        if core::mem::replace(seen, space) != space {
            vcpu.private.ready[0] = Ready::NOT;
        }
        // The host has gone to another program by itself, as at most changes of program, or to a level that is not set up yet. The
        // table is the same for all, and with an empty return stack nothing leads to code that the vCPU has not found there.
        let ready = &mut vcpu.private.ready[level];
        if ready.ctx != ctx || ready.returns == 0 {
            let returns = host.empty_returns(el1);
            *ready = Ready { ctx, returns };
            self.frame.gpr[usize::from(RETURNS)] = returns;
        }
        // SAFETY: the vCPU has been quiet last in `settle`, and goes there now.
        unsafe { self.cache.follow_in(self.number, table, pc) }
    }

    /// Whether only [`Runtime::go`] leads to this address, for a debugger.
    fn stops_at(&self, pc: u64) -> bool {
        self.steps || self.has_points && self.breaks.contains(&Some(pc))
    }

    /// Goes on at the start of a unit, as an exit of the last one would.
    fn go_straight(&mut self, to: Found) {
        self.frame.eflags = Frame::RESET.eflags;
        self.frame.rip = to.host;
    }

    /// What the code was made from that this vCPU just left at `host`.
    fn origin(&self, host: u64) -> Option<Origin> {
        // SAFETY: an address in the cache's memory is that of the unit the vCPU was in. It has not been quiet since:
        // `settle` and `Host::synchronize` come after the last use of what the unit was made from.
        unsafe { self.cache.origin(host) }
    }

    /// The same, with where the registers are there, for a place that the vCPU may have left before.
    fn exit(&mut self, host: u64) -> Option<Box<Exit>> {
        // SAFETY: as in `origin`.
        unsafe { self.exits.at(self.cache, host) }
    }

    /// Notes that `origin` was done by hand, for a tag alone if `tag`. If other code is to do it from now on,
    /// the vCPU leaves the unit.
    fn met(&self, tag: bool, origin: &Origin) -> Option<Way> {
        (tag && self.is_outdated(origin, false)).then(|| Way::To(origin.pc.wrapping_add(4), None))
    }

    /// Notes that the code of `origin` was made for another address than it has met, or for none if `unknown`. True: other
    /// code is to do it from now on, and the unit is gone.
    fn is_outdated(&self, origin: &Origin, unknown: bool) -> bool {
        let is_gone = if unknown {
            self.cache.met_unknown(origin)
        } else {
            self.cache.met(origin)
        };
        if !is_gone {
            return false;
        }
        if let Some(kept) = self.kept
            && let Some(digest) = self.cache.digest(&origin.key)
        {
            let word = (origin.pc - origin.key.va_page) / 4;
            kept.outdate(digest, origin.key.ctx, word as u32);
        }
        true
    }

    /// Goes on in the unit behind the instruction at `at`, which was done here and not by its code.
    fn past(&mut self, vcpu: &mut Vcpu, at: &mut Exit) -> Option<Way> {
        let origin = &at.origin;
        let behind = at.behind.get_or_insert_with(|| self.behind(origin));
        if let Behind::Row(row) = behind
            && registers::load_flags(&mut self.frame, &vcpu.cpu, row.flags)
        {
            row.moves.load(&mut self.frame, &mut vcpu.cpu);
            self.frame.rip = row.start;
            return None;
        }
        Some(Way::To(origin.pc.wrapping_add(4), None))
    }

    /// Where the unit goes on behind the instruction `origin`.
    fn behind(&self, origin: &Origin) -> Behind {
        let pc = origin.pc.wrapping_add(4);
        // Others were done together with it, and they are still to do.
        let alone = origin.row.len == 1 && origin.region.is_none();
        let behind = alone.then(|| {
            // SAFETY: as in `origin`, which found this one since the vCPU left.
            unsafe { self.cache.behind(origin) }
        });
        // What is left of this instruction, or the next one. Other code may lie behind the last of a unit's part. The next one's
        // row is not there either where it needed no code: `Way::To` then costs the look for its unit. Of macOS's 35 instructions
        // that access a device often, that is so behind 2.
        let follows =
            |behind: &Origin| behind.pc == pc || behind.pc == origin.pc && behind.row.commit == 0;
        match behind.flatten().filter(follows) {
            Some(behind) => Behind::Row(Box::new(RowStart {
                start: behind.start,
                flags: behind.row.flags,
                moves: self.exits.moves(&behind),
            })),
            None => Behind::Elsewhere,
        }
    }

    /// The word of the instruction that the vCPU is at, whose unit it left at `at`: the unit's, or if that has none, of a load or store the
    /// one that is there now. That is the unit's as well, unless the guest has written another one and not said so yet, and
    /// then the vCPU may do either, if it does it whole. But it has to be one that `explains` why the unit was left. If not, the
    /// page is looked at as a whole: either the unit is still right, or the vCPU goes on by a new walk, never by the lookup table. That leads
    /// to another unit, or to an abort if the address has no page to run by now. An ARM CPU as well may fetch again at any time.
    fn word(
        &mut self,
        vcpu: &Vcpu,
        host: &mut impl Host,
        at: &mut Exit,
        mut explains: impl FnMut(&Vcpu, u32) -> bool,
    ) -> Result<u32, Way> {
        let origin = &at.origin;
        if let Some(word) = origin.instruction.or(at.word) {
            return Ok(word);
        }
        let frame = origin.key.frame;
        if let Some(word) = host.word(vcpu, frame)
            && explains(vcpu, word)
        {
            return Ok(word);
        }
        let again = Way::To(origin.pc, None);
        (self.asks, self.undone) = (Asks::Page, true);
        let n = (origin.pc - origin.key.va_page) as usize / 4;
        let page = match host.code_page(vcpu, origin.pc) {
            Ok(page) if cache::frame(page.frame, page.words) == frame => page,
            _ => return Err(again),
        };
        if host.copy_code(vcpu, &page, &mut self.words).is_err() {
            return Err(again);
        }
        let words = &self.words[..page.words];
        let is_from = self.cache.is_from(origin.unit, words);
        if is_from == Some(false) {
            self.cache.drop_frame(frame);
        }
        if is_from != Some(true) {
            return Err(again);
        }
        // Any other that the unit doesn't have is arithmetic or a branch, which reach no memory of the guest's.
        let word = words.get(n).copied().filter(|word| is_read_again(*word));
        at.word = word;
        (self.asks, self.undone) = (Asks::Host, false);
        word.ok_or(Way::Stop(Stopped::Lost(self.frame.rip)))
    }

    /// Does what a stub is for. `None`: the unit goes on where the frame says.
    fn stub(
        &mut self,
        vcpu: &mut Vcpu,
        host: &mut impl Host,
        translator: &mut impl Translate,
        stub: Stub,
        exit: &mut Exit,
    ) -> Option<Way> {
        let word = match self.word(vcpu, host, exit, |_, word| is_read_again(word)) {
            Ok(word) => word,
            Err(way) => return Some(way),
        };
        let Exit { origin, moves, .. } = exit;
        let immediate = (word >> 5) as u16;
        let value = self.frame.gpr[0];
        let raise = |vcpu: &mut Vcpu, host: &mut dyn Host, exception| {
            Some(after(
                host.exception(vcpu, exception),
                origin.pc.wrapping_add(4),
            ))
        };
        let next = match stub {
            // Of all that lead to an exception, these alone are done then.
            Stub::Svc | Stub::Hvc if self.steps => {
                host.has_stepped(vcpu);
                let exception = match stub {
                    Stub::Svc => Exception::Svc(immediate),
                    _ => Exception::Hvc(immediate),
                };
                return raise(vcpu, host, exception);
            }
            Stub::Svc => return raise(vcpu, host, Exception::Svc(immediate)),
            Stub::Hvc => return raise(vcpu, host, Exception::Hvc(immediate)),
            Stub::Brk => return raise(vcpu, host, Exception::Brk(immediate)),
            Stub::Undefined => return raise(vcpu, host, Exception::Undefined(word)),
            Stub::Eret => return raise(vcpu, host, Exception::Eret),
            Stub::FloatTrapped => return raise(vcpu, host, Exception::FloatTrapped),
            // The host didn't do it at once.
            Stub::Quick => {
                let long = match (immediate >> 14, word >> 21 & 1) {
                    (1, _) => Stub::Tlbi,
                    (_, 0) => Stub::SysWrite,
                    _ => Stub::SysRead,
                };
                return self.stub(vcpu, host, translator, long, exit);
            }
            Stub::SysRead if SysReg(immediate) == SysReg::FPCR => {
                self.frame.gpr[0] = vcpu.cpu.fpcr.into();
                return None;
            }
            Stub::SysRead if SysReg(immediate) == SysReg::FPSR => {
                self.frame.gpr[0] = vcpu.cpu.fpsr().into();
                return None;
            }
            Stub::SysWrite if SysReg(immediate) == SysReg::FPSR => {
                vcpu.cpu.set_fpsr(value as u32);
                // MXCSR's modes go by it.
                self.load(vcpu, moves);
                return None;
            }
            Stub::SysRead => {
                return match host.sys_read(vcpu, SysReg(immediate)) {
                    Some(value) => {
                        self.frame.gpr[0] = value;
                        None
                    }
                    None => raise(vcpu, host, Exception::Undefined(word)),
                };
            }
            Stub::SysWrite => {
                let before = (ctx(vcpu), host.space(vcpu));
                if SysReg(immediate) == SysReg::FPCR {
                    vcpu.cpu.set_fpcr(value as u32);
                } else {
                    match host.sys_write(vcpu, SysReg(immediate), value) {
                        Some(Next::Resume) => {}
                        Some(next) => return Some(after(next, 0)),
                        None => return raise(vcpu, host, Exception::Undefined(word)),
                    }
                }
                // PAN means nothing while the MMU is off, and does once it is on.
                self.frame.eflags &= !Frame::OPEN;
                if (ctx(vcpu), host.space(vcpu)) != before {
                    // The rest of the unit is for what was there before.
                    return Some(Way::To(origin.pc.wrapping_add(4), None));
                }
                self.load(vcpu, moves);
                return None;
            }
            Stub::Tables => {
                // The host has seen to them as the vCPU left the unit.
                self.load(vcpu, moves);
                return None;
            }
            Stub::Op(number) => {
                translator.operate(number, &mut vcpu.cpu, word);
                self.load(vcpu, moves);
                return None;
            }
            Stub::Mem(number) => {
                let reach = translator.reach(vcpu, word);
                let tag = reach.is_some_and(|reach| is_here_for_tag(vcpu, reach));
                let way =
                    by_hand(vcpu, host, translator, number, word).or_else(|| self.met(tag, origin));
                if way.is_none() {
                    self.load(vcpu, moves);
                }
                return way;
            }
            Stub::Moved => {
                let again = self.frame.gpr[2].checked_sub(1);
                if self.is_outdated(origin, again.is_some())
                    && let Some(word) = again
                {
                    // Now, as the vCPU may not come again before the machine ends, and then the next start would do all this once more. If
                    // it can't be, whoever comes next has it made.
                    vcpu.cpu.pc = origin.key.va_page + word * 4;
                    let _ = self.code(vcpu, host, translator, false, &mut None);
                    vcpu.cpu.pc = origin.pc;
                }
                return Some(Way::To(value, None));
            }
            Stub::Tlbi | Stub::Ic | Stub::Dc | Stub::At => host.maintain(vcpu, word, value),
            Stub::DsbIsh => {
                // No access before it may still be on its way. A host may come here by `syscall` and go back
                // by `sysret`, and neither waits for one.
                fence(SeqCst);
                host.synchronize(vcpu, word)
            }
            Stub::Wfi | Stub::Wfe | Stub::Sev | Stub::Yield => host.wait(vcpu, word),
            Stub::Lookup | Stub::Walk | Stub::Link | Stub::Site => {
                return Some(Way::Stop(Stopped::Lost(self.frame.rip)));
            }
        };
        // These may have dropped the unit, and waited for this vCPU to let go of it.
        Some(after(next, origin.pc.wrapping_add(4)))
    }

    /// The ARM CPU's state at the start of the instruction `origin`.
    fn take(&mut self, vcpu: &mut Vcpu, origin: &Origin, moves: &Moves) {
        moves.store(&mut vcpu.cpu, &mut self.frame, origin.row.flags);
        if let Some(region) = &origin.region {
            registers::make(region, &mut vcpu.cpu, &self.frame, origin.row.flags);
        }
        vcpu.cpu.pc = origin.pc;
    }

    /// The ARM CPU's registers from where units meet.
    fn store_between(&mut self, vcpu: &mut Vcpu) {
        let (cpu, frame) = (&mut vcpu.cpu, &mut self.frame);
        self.exits.between.store(cpu, frame, FlagsAt::Saved);
    }

    fn load(&mut self, vcpu: &mut Vcpu, moves: &Moves) {
        moves.load(&mut self.frame, &mut vcpu.cpu);
    }
}

/// The vCPU's tables, for the cache.
struct Tables<'a, H> {
    host: &'a mut H,
    is_called: &'a Cell<bool>,
}

impl<'a, H> Tables<'a, H> {
    /// `is_called` says at the end whether the vCPU was called when it was last asked: what found nothing may have been given up for that.
    fn new(host: &'a mut H, is_called: &'a Cell<bool>) -> Tables<'a, H> {
        Tables { host, is_called }
    }
}

impl<H: Host> Walks for Tables<'_, H> {
    fn look(&mut self, pages: &mut [Asked]) {
        self.host.look(pages);
    }

    fn compare(&mut self, looks: &mut [Look]) {
        self.host.compare(looks);
    }

    fn is_called(&mut self) -> bool {
        self.is_called.set(self.host.is_called());
        self.is_called.get()
    }
}

/// What the vCPU can read, for a translation of the page at `va_page`.
struct Peeks<'a, H> {
    host: &'a mut H,
    vcpu: &'a Vcpu,
    va_page: u64,
}

impl<H: Host> Peek for Peeks<'_, H> {
    fn read(&mut self, at: i64, to: &mut [u8]) -> bool {
        self.host
            .peek(self.vcpu, self.va_page.wrapping_add_signed(at), to)
    }

    fn pointer(&mut self, at: i64) -> Option<i64> {
        let mut pointer = [0; 8];
        if !self.read(at, &mut pointer) {
            return None;
        }
        let by = u64::from_le_bytes(pointer).wrapping_sub(self.va_page);
        let by = by.cast_signed();
        // macOS has its libraries some 2.3 GiB behind a program, and each at a place of its own in every start. The file would have
        // units that are wrong then, and all others of their page go with one of these.
        let is_near = i32::try_from(by.wrapping_sub(at)).is_ok();
        let lasts = is_near || self.host.is_shared(self.vcpu, self.va_page);
        Some(if lasts { by } else { AWAY })
    }
}

/// How often instructions raised an exception that the CPU raises for a number: a count for each address, by its hash. Two that share one
/// have their units made again sooner. Nobody loses a count to others, however many there are: a window is drawn with sixty instructions
/// by turns that meet a NaN.
struct Traps(Box<[Trapped]>);

#[derive(Clone, Copy, Default)]
struct Trapped {
    /// The last one here: its address and its word.
    pc: u64,
    word: u32,
    times: u32,
}

impl Traps {
    const PLACES: usize = 512;
    /// So many cost as much as to make a unit once more.
    const MANY: u32 = 100;
    /// Of what is counted together, as an instruction is in one page.
    const PAGE: u64 = 4096;

    /// Counts one more. True after [`Traps::MANY`], and after twice as many each time: a unit from before may have the instruction too, and
    /// some numbers raise an exception in any code.
    fn again(&mut self, pc: u64, word: u32) -> bool {
        let place =
            (pc >> 2).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (u64::BITS - Traps::PLACES.ilog2());
        let trapped = &mut self.0[place as usize];
        let times = trapped.times.saturating_add(1);
        *trapped = Trapped { pc, word, times };
        times.is_multiple_of(Traps::MANY) && (times / Traps::MANY).is_power_of_two()
    }

    /// The others in the page of `pc` that are half as far, and their words.
    fn beside(&self, pc: u64) -> impl Iterator<Item = (u64, u32)> {
        let trapped = self.0.iter().filter(move |trapped| {
            trapped.pc != pc
                && trapped.pc / Traps::PAGE == pc / Traps::PAGE
                && trapped.times >= Traps::MANY / 2
        });
        trapped.map(|trapped| (trapped.pc, trapped.word))
    }
}

/// Where an address is in [`Runtime::places`].
const fn place_of(pc: u64) -> usize {
    (pc >> 2) as usize % PLACES
}

/// What is known of an address that the vCPU was stopped at, or has come back to, lately in the middle of a unit.
fn came(places: &mut [Option<Came>], pc: u64, ctx: Ctx) -> Option<&mut Came> {
    let came = places[place_of(pc)].as_mut();
    came.filter(|came| (came.pc, came.ctx) == (pc, ctx))
}

/// What the code to run now depends on.
fn ctx(vcpu: &Vcpu) -> Ctx {
    vcpu.private.ctx.with(vcpu.cpu.float_ctx())
}

/// Where to go after something that ended the stay in a unit.
fn after(next: Next, resume: u64) -> Way {
    match next {
        Next::Resume => Way::To(resume, None),
        Next::Goto(pc) => Way::To(pc, None),
        Next::Leave => Way::Stop(Stopped::Left),
    }
}

/// The same for what lets the unit go on: `None`.
fn onwards(next: Next) -> Option<Way> {
    (next != Next::Resume).then(|| after(next, 0))
}

/// Has the translator do the instruction `word` at `pc`, or a part of it, again and again as long as
/// the host sees to it that a failing access would work. `None`: it is done.
fn by_hand(
    vcpu: &mut Vcpu,
    host: &mut impl Host,
    translator: &mut impl Translate,
    number: u16,
    word: u32,
) -> Option<Way> {
    loop {
        let answer = match translator.access(number, vcpu, word, host) {
            Ok(()) => return None,
            Err(Undone::Fault(Access { va, write })) => host.data_fault(vcpu, word, va, write),
            Err(Undone::Unaligned(access)) => {
                host.exception(vcpu, Exception::Unaligned(access)).into()
            }
            Err(Undone::Unknown) => {
                let resume = vcpu.cpu.pc.wrapping_add(4);
                return Some(after(
                    host.exception(vcpu, Exception::Undefined(word)),
                    resume,
                ));
            }
        };
        if let AfterFault::Next(next) = answer
            && let Some(way) = onwards(next)
        {
            return Some(way);
        }
    }
}

/// A fault of the host's instruction as one of ARM's, whose instruction has this [`Translate::reach`]. An atomic may read before it writes, an instruction
/// that clears a block may have an address inside of it, and the unit may have taken a tag out.
#[must_use]
pub fn as_arm_has_it(Access { va, write }: Access, reach: Option<Reach>) -> Access {
    reach.map_or(Access { va, write }, |reach| {
        let tag = if is_low(reach.va) {
            reach.va & !without_tag(u64::MAX)
        } else {
            0
        };
        Access {
            va: (va | tag).max(reach.va),
            write: write || reach.write,
        }
    })
}

/// Whether an address is of the low half, by the bit below the tag.
fn is_low(va: u64) -> bool {
    va >> 55 & 1 == 0
}

fn without_tag(va: u64) -> u64 {
    va & ((1 << 56) - 1)
}

/// Whether an access starts at an address of the low half with a tag, which a unit could take out.
fn is_tagged(vcpu: &Vcpu, reach: Reach) -> bool {
    vcpu.private.ctx.has(Ctx::TBI) && is_low(reach.va) && without_tag(reach.va) != reach.va
}

/// Whether an access of a wide machine's kernel starts where x86 has no address for it, and a unit could add what leads to another.
fn is_moved(vcpu: &Vcpu, reach: Reach) -> bool {
    vcpu.private.moved != 0
        && vcpu.private.ctx.has(Ctx::EL1)
        && !reach.user
        && wide::is_moved(reach.va)
}

/// Whether the unit would have done an access itself, which it leaves to [`Stub::Mem`], had there been no tag.
/// Not so another one than LDTR and STTR: that is done by hand because PAN has a say in it, and always will be.
fn is_here_for_tag(vcpu: &Vcpu, reach: Reach) -> bool {
    reach.user && is_tagged(vcpu, reach) && without_tag(reach.va) < vcpu.private.low_end
}

/// What a fault was for that the CPU told no address of.
fn without_address(
    vcpu: &mut Vcpu,
    host: &mut impl Host,
    (word, reach): (u32, Reach),
    added: Option<u64>,
) -> AfterFault {
    let Reach {
        va, read, write, ..
    } = reach;
    let missing = added.map_or_else(|| not_canonical(reach), |added| without_place(reach, added));
    if let Some(end) = missing {
        // x86 looks at all addresses of an access before the tables. ARM goes by the first that fails,
        // and that may be one before the end of the low half.
        let before = end != va && host.read(vcpu, va, &mut [0]).is_err();
        match host.data_fault(vcpu, word, if before { va } else { end }, write) {
            // It would work, but not for the CPU: the address has a tag.
            AfterFault::Next(Next::Resume) => AfterFault::ByHand,
            answer => answer,
        }
    } else {
        let write = write && !read;
        host.exception(vcpu, Exception::Unaligned(Access { va, write }))
            .into()
    }
}

/// [`not_canonical`] for a wide machine, where this is added to the address. Its accesses may also go round the end of x86's addresses.
fn without_place(reach: Reach, added: u64) -> Option<u64> {
    let has_place = |va: u64| {
        let at = va.wrapping_add(added).cast_signed();
        at << 16 >> 16 == at
    };
    let last = reach.va.wrapping_add(reach.bytes.saturating_sub(1));
    if !has_place(reach.va) {
        return Some(reach.va);
    }
    // All of an access lies in two pages at most.
    (!has_place(last)).then_some(last & !0xfff)
}

/// The first of the addresses that x86 has no page for whatever the tables say: bits 63 to 47 differ.
fn not_canonical(reach: Reach) -> Option<u64> {
    const LOW_END: u64 = 1 << 47;
    const HIGH_START: u64 = !(LOW_END - 1);
    if (LOW_END..HIGH_START).contains(&reach.va) {
        return Some(reach.va);
    }
    (reach.va < LOW_END && LOW_END - reach.va < reach.bytes).then_some(LOW_END)
}

fn clear(unit: &mut Unit) {
    unit.code.clear();
    unit.used.clear();
    unit.entries.clear();
    unit.side.clear();
    unit.maps.clear();
    unit.is_region = false;
    unit.low.clear();
    unit.exits.clear();
    unit.relocs.clear();
}
