//! A guest whose vCPUs do what is on their lists, and the machine that runs it.
//!
//! EL1 has one page of code, which all programs have in common; each of its instructions does what is next on the
//! vCPU's list. An instruction of EL0 goes on to the same place in the next page or in that of the next table, by a jump
//! that is linked, or wherever the list says, as a branch to a register does. So a program's code does nothing, and is
//! wrong only where it is another page's than the vCPU may run. A unit holds two that do the same: the second is for who
//! comes back to the middle.
use core::ops::Range;
use core::ptr::NonNull;
use core::sync::atomic::Ordering::{Relaxed, SeqCst};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize};
use std::boxed::Box;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::vec::Vec;

use cache::{
    Addresses, Area, Asked, Cache, Entry, Found, Gates, Image, Key, Level, Look, MARKS, MarkSet,
    Moment, OfTable, PlaceError, Says, SiteId, Walks,
};
use mmu::{Access, Op, Regime, Registers, Tables};
use runtime::{
    AfterFault, CodePage, Exception, Fault, Frame, Hints, Host, Left, Memory, Next, PAGE_WORDS,
    Peek, Reach, Runtime, Stopped, SysReg, Translate, Undone,
};
use state::host::RETURNS;
use state::{Cpu, Features, Plan, Ready, Vcpu};
use unit::{
    CALL, Ctx, EntryPoint, Exit, FlagsAt, JMP, MapId, Reloc, Row, SpaceId, Stub, Unit, Words,
};

use super::tlb::{self, Cpus, Drop, KERNEL, KERNEL_ROOT, PAGE, PART, Program};
use super::turns::{self, Choice, Ran, step, wait, wait_for};
use crate::codes::{Around, Codes, Shared, Watched};

/// What a vCPU is to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Do {
    /// EL0 runs an instruction there.
    Run(u64),
    /// The same by a branch that may have a guess of where it goes. A run of a history is short, so it asks twice the first time.
    Branch(u64),
    /// The same again and again, until all others are done, or do the same.
    Loop(u64),
    /// EL0 calls a function there. It comes back to the caller's own address.
    Bl(u64),
    /// EL0 returns to there, by the return stack if that is what the last pair on it says.
    Ret(u64),
    /// EL0 goes on at the instruction behind this one, where an interrupt stopped it once.
    Back(u64),
    /// EL1 does, for once.
    Call(u64),
    /// EL1 calls a function there, wherever it is, and does what is next on the list in that.
    KernelBl(u64),
    /// EL1 returns to there, as [`Do::Ret`] by its own return stack.
    KernelRet(u64),
    /// On the next way to EL1 nobody keeps where EL0's return stack is: the way back is with its place of before.
    Unkept,
    /// Goes to another program, or turns the MMU off. EL1 has no code of its own then but what it is at.
    Program(Program),
    /// The same as a unit does it by itself, if it may: the vCPU goes on there, and the monitor sees to it at the next way out.
    Switch(Program),
    /// Writes an entry of a table: where, and what.
    Write(u64, u64),
    /// Writes other code to a frame.
    Code(u64),
    /// For all vCPUs, or this one.
    Tlbi(Drop, All),
    Dsb,
    /// Places a [region](cache::regions) of these two pages, by their frames and addresses, that begins at the first one.
    Region([(u64, u64); 2]),
    /// The same of three pages.
    Wide([(u64, u64); 3]),
    /// EL0 asks for another unit in place of the one that it is in, which goes alone. In a region it asks for nothing.
    Met,
    /// Has all units of EL0 go by [where they stopped](Cache::go_by), and stop where any way on begins.
    Stops,
    /// Has the units of a page [end](Cache::split_at) in front of its second instruction, by its frame and address.
    Split(u64, u64),
    /// Goes on once this has been said so often.
    Await(usize),
    /// The same, but it sleeps in the monitor until then.
    Sleep(usize),
    Tell,
    /// Tells, and the plan of [`Choice::Plan`] begins.
    Start,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum All {
    Cpus,
    Here,
}

/// In place of a program: this is no vCPU of the cache's, but the monitor's own, which nobody waits for. It places regions, splits units and
/// has them stop while all others run. Such ones are the last of a history.
pub(crate) const HELPS: Program = (0, 1);

/// What a history starts with.
#[derive(Clone, Debug)]
pub(crate) struct History {
    /// The entries of all tables.
    pub(crate) words: BTreeMap<u64, u64>,
    /// For each vCPU, its program and what it does.
    pub(crate) cpus: Vec<(Program, Vec<Do>)>,
    /// How many units there is room for.
    pub(crate) units: usize,
}

/// How a history went.
pub(crate) struct Went {
    pub(crate) ran: Ran,
    /// The [`Event`]s that it had, a bit for each.
    pub(crate) events: u32,
}

/// EL1's page, its table, and that one's.
pub(crate) const KERNEL_FRAME: u64 = 0x7000_0000;
pub(crate) const KERNEL_TABLE: u64 = 0x7100_0000;

/// For so many units of EL1's there is room.
pub(crate) const KERNEL_UNITS: usize = 64;

const SVC: u32 = 0xd400_0001;
/// `dsb ish`: any word that the runtime asks the host about.
const DSB: u32 = 0xd503_3b9f;

/// Three quarters of the bytes that a unit takes with its stubs and gates, and the entries of a lookup table.
const UNIT: usize = 144;
const ENTRIES: u32 = 4;
/// The unit's jumps: where they are, each with its displacement at a multiple of 4, and how far they go.
const JUMPS: [(u32, u64); 3] = [(3, 4), (11, PAGE), (19, PART)];
const JUMP_LEN: u32 = 5;
/// Where the unit has its own ARM address, behind the jumps.
const ITS_PC: u32 = 24;
/// Where the unit's second instruction is, between them.
const SECOND: u32 = 8;
/// The jump that an address in a register is taken by, and where it goes at first: to look for the address in the table.
const SITE: u32 = 35;
const LOOKS: u32 = 40;
/// The call of a stub, which a jump goes to that is not linked. No unit and no gate begins with one.
const STUB_LEN: u32 = 5;
/// So far behind the others is the stub for a branch that asks.
const ASKS: u64 = 16;

/// A region has a piece for each page, one behind the other. Each begins with this, how many there are, and which one it is.
const PIECE: u32 = 32;
const IN_REGION: u8 = 0x9b;
const INT3: u8 = 0xcc;

/// `rsp` of an empty return stack, and the bytes of a pair.
const EMPTY: u64 = 1 << 16;
const PAIR: u64 = 16;

/// What a history may be about, and is to have in one of its orders at least.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// A vCPU runs other code at an address than was run there last, by whatever vCPU and in whatever program.
    Other,
    /// A `dsb` waits for a vCPU that is in translated code.
    Waits,
    /// Another vCPU's store to a table or to code, or its `TLBI`, comes while a vCPU looks for the code that it goes to next.
    Overtaken,
    /// A vCPU goes from one page to the other in a region.
    InRegion,
    /// It comes to a stop, and by the time that it is let on that was put back, or is there anew.
    Stopped,
    /// A unit goes by [`Do::Met`].
    Met,
    /// A page of code is used at another address than it was made for.
    Moved,
    /// A drop overtakes who [`HELPS`] with a region.
    Refused,
}

/// How many kinds there are, by the last one.
pub(crate) const EVENTS: usize = Event::Refused as usize + 1;

struct Guest {
    cpus: Mutex<Cpus>,
    each: Vec<Each>,
    told: AtomicUsize,
    /// The [`Event`]s that there were, a bit for each.
    events: AtomicU32,
    /// How many stores to tables and code and `TLBI`s there were.
    changes: AtomicU64,
    /// How often stops were put back.
    stopped: AtomicU64,
    /// The code that somebody ran last at each page.
    ran: Mutex<BTreeMap<u64, (u64, u16)>>,
    /// How many `TLBI`s for all vCPUs there were.
    tlbis: AtomicU64,
    /// Of each 4 KiB of tables that somebody has written.
    kept: Mutex<BTreeMap<u64, Kept>>,
}

/// How the vCPUs keep 4 KiB of tables, as the shadow tables have it: whoever is about to write there stops to, and all others go on.
#[derive(Default)]
struct Kept {
    /// How often one has stopped to.
    stopped: u64,
    /// Those that don't keep it now. What they write next changes nothing here.
    not_by: Vec<usize>,
}

/// What the others see of a vCPU.
#[derive(Default)]
struct Each {
    /// It is to leave translated code.
    asked: AtomicBool,
    /// It may be off its CPU: from when it leaves translated code until right before it looks whether it is to, and at
    /// each such look.
    held: AtomicBool,
    /// It is through with its list, or does nothing but wait for the others to be.
    idle: AtomicBool,
}

impl Guest {
    fn cpus(&self) -> MutexGuard<'_, Cpus> {
        self.cpus.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Words of a page of code: all are the same.
    fn copy(&self, frame: u64, to: &mut [u32]) {
        step();
        let code = u32::from(self.cpus().code(frame)) << 5;
        to.fill(if frame == KERNEL_FRAME {
            DSB
        } else {
            SVC | code
        });
    }

    /// [`Do::Tell`], or [`Do::Start`].
    fn tell(&self, tells: &Do) {
        if matches!(tells, Do::Start) {
            turns::start();
        }
        self.told.fetch_add(1, SeqCst);
    }

    fn kept(&self) -> MutexGuard<'_, BTreeMap<u64, Kept>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A vCPU's store to a table. It stops to keep the page before that.
    fn write(&self, cpu: usize, at: u64, entry: u64) {
        {
            let mut kept = self.kept();
            let page = kept.entry(at / 4096).or_default();
            if !page.not_by.contains(&cpu) {
                page.not_by.push(cpu);
                page.stopped += 1;
            }
        }
        step();
        self.cpus().write(cpu, at, entry);
    }

    /// A vCPU keeps again what it has written.
    fn keep(&self, cpu: usize) {
        step();
        for page in self.kept().values_mut() {
            page.not_by.retain(|&by| by != cpu);
        }
    }

    fn has(&self, event: Event) {
        self.events.fetch_or(1 << event as u32, Relaxed);
    }
}

impl Watched for Guest {
    fn unwritten(&self, at: u64) -> Option<u64> {
        step();
        let kept = self.kept();
        let Some(page) = kept.get(&(at / 4096)) else {
            return Some(1);
        };
        page.not_by.is_empty().then_some(page.stopped << 8 | 1)
    }
}

impl Tables for Guest {
    fn read(&self, at: u64) -> Option<u64> {
        step();
        Some(self.cpus().read(at))
    }
}

fn registers(program: Program) -> Registers {
    let (asid, root) = program;
    Registers {
        sctlr: u64::from(program != tlb::OFF),
        // 36 bits of address in both halves, pages of 16 KiB, and 16 bits of ASID.
        tcr: 28 | 2 << 14 | 28 << 16 | 1 << 30 | 5 << 32 | 1 << 36,
        ttbr0: root | u64::from(asid) << 48,
        ttbr1: KERNEL_ROOT,
        mair: 0xff,
        pa_bits: 48,
        wide: false,
    }
}

fn regime(program: Program) -> Regime {
    Regime::new(&registers(program)).unwrap()
}

/// A vCPU, and the machine around it.
struct Own<'a> {
    number: usize,
    marks: &'static MarkSet,
    guest: &'a Guest,
    shared: &'a Shared,
    regime: Regime,
    codes: Codes,
    list: VecDeque<Do>,
    /// Where an ERET goes.
    to: u64,
    /// The return stacks of EL0 and EL1 from their ends down: ARM addresses, each with the host's.
    returns: [Vec<(u64, u64)>; 2],
    /// The last drop that it has come out for by itself.
    told: Moment,
    /// [`Do::Unkept`] was the last thing.
    unkept: bool,
    /// Units may do [`Do::Switch`], and one has: to this program.
    may_switch: bool,
    switched: Option<Program>,
    /// Where interrupts stopped it, by the ARM address, with the context there: the monitor remembers some of these.
    stops: BTreeMap<u64, (Ctx, cache::Middle)>,
    /// Where EL0 is to be, once it has been sent anywhere.
    is_at: Option<u64>,
    /// That of [`At`].
    stubs: u64,
    /// How many of the [changes](Guest::changes) are its own, and how many others there were as it left translated code.
    own: u64,
    since: u64,
}

/// Where a branch to an address in a register goes.
enum Goes {
    /// To the code of a unit, or its gate.
    There,
    /// To the lookup table.
    Looks,
    /// To a stub, which it calls: that of the site, or of a guess that is not linked.
    Asks(Stub),
}

struct Waits<'a> {
    guest: &'a Guest,
}

impl Around for Waits<'_> {
    type Tables = Guest;

    fn look<T>(&mut self, mut read: impl FnMut(&Guest) -> T) -> T {
        // As the shadow tables do it, but for their waiting if it takes long: a history has an end.
        let tlbis = &self.guest.tlbis;
        loop {
            step();
            let begun = tlbis.load(SeqCst);
            let read = read(self.guest);
            step();
            if tlbis.load(SeqCst) == begun {
                turns::looked();
                return read;
            }
        }
    }

    fn pause_for(&mut self, cpu: usize) {
        wait_for(cpu);
    }

    fn is_held(&self, cpu: usize, _: u32) -> bool {
        step();
        self.guest.each[cpu].held.load(SeqCst)
    }
}

impl<'a> Own<'a> {
    fn changes(&mut self) {
        self.guest.changes.fetch_add(1, Relaxed);
        self.own += 1;
    }

    /// How many changes there were by others.
    fn others(&self) -> u64 {
        self.guest.changes.load(Relaxed) - self.own
    }

    fn call(&self, cpus: u64) {
        for (cpu, other) in self.guest.each.iter().enumerate() {
            if cpus >> cpu & 1 != 0 {
                step();
                other.asked.store(true, SeqCst);
            }
        }
    }

    /// As the monitor does.
    fn go_in(&mut self) {
        self.shared.cache.go_in(self.number);
        if let Some(moment) = self.shared.cache.missed(self.number)
            && self.told != moment
        {
            self.told = moment;
            self.guest.each[self.number].asked.store(true, SeqCst);
        }
    }

    fn around(&self) -> Waits<'a> {
        Waits { guest: self.guest }
    }

    /// The unit at the host address `at` is what the vCPU runs now: it must be one that an ARM CPU could run. Returns the ARM
    /// address and the host's of its start, or of its piece in a region.
    fn check(&self, at: u64) -> (u64, u64) {
        // SAFETY: only read. If the cache is wrong, and gave the unit's memory away, this finds another one, or none.
        let origin = unsafe { self.shared.cache.origin(at) };
        let Some(origin) = origin else {
            panic!("vCPU {} runs what is no unit any more", self.number);
        };
        let host = origin.start - u64::from(origin.row.host % PIECE);
        let its_pc = (host + u64::from(ITS_PC)) as *const u64;
        // SAFETY: only read, in the unit.
        let its_pc = unsafe { its_pc.read_volatile() };
        let second = u64::from(origin.row.host % PIECE == SECOND);
        assert_eq!(
            its_pc + second * 4,
            origin.pc,
            "vCPU {} has another address",
            self.number
        );
        if (KERNEL..KERNEL + PAGE).contains(&origin.pc) {
            assert_eq!(origin.key.frame, KERNEL_FRAME, "of the kernel");
            return (its_pc, host);
        }
        let page = origin.pc & !(PAGE - 1);
        let code = origin.instruction.unwrap_or_default() >> 5;
        let has = (origin.key.frame, code as u16);
        let cpus = self.guest.cpus();
        assert!(
            cpus.may_run(self.number, page, has),
            "vCPU {} runs {has:x?} at {:#x}, where it may only find frames {:x?}, and code {}",
            self.number,
            origin.pc,
            cpus.frames(self.number, page),
            cpus.code(origin.key.frame),
        );
        let ran = self.guest.ran.lock();
        let last = ran
            .unwrap_or_else(PoisonError::into_inner)
            .insert(page, has);
        if last.is_some_and(|last| last != has) {
            self.guest.has(Event::Other);
        }
        (its_pc, host)
    }

    /// Goes over the first byte of the instruction at `at`, as a CPU and `way` do. An `int3` that it finds there may be gone, or be there
    /// again, by the time that somebody looks whose it is.
    fn go_over(&self, at: u64) {
        // SAFETY: a unit's byte, which the cache writes with atomic stores.
        let byte = unsafe { &*(at as *const AtomicU8) };
        step();
        if byte.load(SeqCst) != INT3 {
            return;
        }
        let before = self.guest.stopped.load(SeqCst);
        step();
        // SAFETY: this vCPU is in the unit.
        let goes_on = unsafe { self.shared.cache.pass(at) };
        assert!(
            goes_on,
            "vCPU {} is at an int3 that nobody put there",
            self.number
        );
        if self.guest.stopped.load(SeqCst) != before {
            self.guest.has(Event::Stopped);
        }
    }

    /// Where the jump at `at` leads.
    fn jump(at: u64) -> u64 {
        let from = (at + 1) as *const AtomicU32;
        // SAFETY: the jump's displacement, which the cache writes with atomic stores.
        let distance = unsafe { &*from }.load(SeqCst).cast_signed();
        (at + u64::from(JUMP_LEN)).wrapping_add_signed(distance.into())
    }

    /// The stub that is called at `at`, where a jump led.
    fn called(at: u64) -> Option<Stub> {
        // SAFETY: the bytes of a stub, a gate, a unit or a guess, which were there before the jump led there.
        let [call, distance @ ..] = unsafe { (at as *const [u8; 5]).read_unaligned() };
        if call != CALL {
            return None;
        }
        // Nobody writes it later, so it may lie anywhere.
        let distance = i32::from_le_bytes(distance);
        let to = (at + u64::from(JUMP_LEN)).wrapping_add_signed(distance.into());
        Some(match to % (2 * ASKS) == ASKS {
            true => Stub::Site,
            false => Stub::Link,
        })
    }

    /// Where the unit's branch to the address `to` goes, by its guesses. `rip` gets where that is.
    fn branch(rip: &mut u64, to: u64) -> Goes {
        let unit = *rip;
        let mut at = Own::jump(unit + u64::from(SITE));
        loop {
            step();
            if at == unit + u64::from(LOOKS) {
                return Goes::Looks;
            }
            if let Some(stub) = Own::called(at) {
                *rip = at + u64::from(STUB_LEN);
                return Goes::Asks(stub);
            }
            // SAFETY: a gate's bytes, or a unit's, a stub's or a guess's. If the cache is wrong, `check` finds it, or this.
            let bytes = unsafe { (at as *const [u8; 13]).read_unaligned() };
            match bytes {
                // mov rcx, an address; cmp rcx, rax; jne; three prefixes and a jump
                [0x48, 0xb9, pc @ .., 0x48, 0x39, 0xc1] => {
                    let is_it = u64::from_le_bytes(pc) == to;
                    // Of either the opcode's last byte is in front of the displacement.
                    at = Own::jump(at + if is_it { 22 } else { 14 });
                }
                _ => {
                    *rip = at;
                    return Goes::There;
                }
            }
        }
    }

    /// Where the unit's code is, of which there is a piece at `host`, if it is a region.
    fn region(host: u64) -> Option<Range<u64>> {
        // SAFETY: only read, in the unit's code, before its jumps.
        let [is_region, count, n] = unsafe { (host as *const [u8; 3]).read_volatile() };
        (is_region == IN_REGION).then(|| {
            let start = host - u64::from(n) * u64::from(PIECE);
            start..start + u64::from(count) * u64::from(PIECE)
        })
    }

    /// The other vCPUs have nothing more to do.
    fn is_last(&self) -> bool {
        let others = self.guest.each.iter().enumerate();
        others
            .filter(|&(cpu, _)| cpu != self.number)
            .all(|(_, other)| other.idle.load(SeqCst))
    }

    /// The tables are others: what [`Host::enter`] does first when it is back, and `way` before it goes anywhere.
    fn catch_up(&mut self, vcpu: &mut Vcpu) {
        if let Some(to) = self.switched.take() {
            self.follow(vcpu, to);
        }
    }

    fn follow(&mut self, vcpu: &mut Vcpu, to: Program) {
        let before = core::mem::replace(&mut self.regime, regime(to));
        let ready = &mut vcpu.private.ready[0];
        self.codes
            .follow(self.shared, (&before, &self.regime), ready);
    }

    /// Goes to the other level by itself, as `way` does, if its lookup table is current.
    fn goes_by_itself(&mut self, vcpu: &mut Vcpu, frame: &mut Frame, to: Ctx) -> bool {
        self.catch_up(vcpu);
        let to = to.with(vcpu.cpu.float_ctx());
        let from = usize::from(vcpu.private.ctx.has(Ctx::EL1));
        let ready = vcpu.private.ready[usize::from(to.has(Ctx::EL1))];
        if ready.returns == 0 || ready.ctx != to {
            return false;
        }
        vcpu.private.ctx = to;
        let returns = &mut frame.gpr[usize::from(RETURNS)];
        let left = core::mem::replace(returns, ready.returns);
        if !core::mem::take(&mut self.unkept) {
            vcpu.private.ready[from].returns = left;
        }
        true
    }

    /// An interrupt stops it at the second instruction of the unit at `host`, as far as [`Do::Back`] tells. The monitor may have forgotten
    /// the place by the time of the `ERET`, and then the runtime knows the way back: here so with every other one.
    fn stops_in(&mut self, ctx: Ctx, (pc, host): (u64, u64)) {
        if self.list.len() % 2 != 0 {
            self.stops.remove(&(pc + 4));
            return;
        }
        let cache = &self.shared.cache;
        // SAFETY: the vCPU is in the unit.
        let origin = unsafe { cache.origin(host + u64::from(SECOND)) };
        // SAFETY: the same.
        let place = origin.and_then(|origin| unsafe { cache.left_at(&origin) });
        if let Some(place) = place {
            self.stops.insert(pc + 4, (ctx, place));
        }
    }

    /// Whether an `ERET` to `pc` leads to such a place, as `way` asks where no unit begins there.
    fn stopped_at(&self, ctx: Ctx, pc: u64) -> Option<u64> {
        let (_, place) = self.stops.get(&pc).filter(|stop| stop.0 == ctx)?;
        step();
        // SAFETY: the vCPU is between two units, and goes there now or not at all.
        unsafe { self.shared.cache.again(self.number, place) }.then_some(place.start)
    }

    /// A call puts the way back to the unit at `frame.rip` on the return stack.
    fn push(&mut self, frame: &mut Frame, el1: bool, pc: u64) {
        let returns = &mut frame.gpr[usize::from(RETURNS)];
        let pairs = &mut self.returns[usize::from(el1)];
        pairs.truncate(((EMPTY - *returns) / PAIR) as usize);
        pairs.push((pc, frame.rip));
        *returns -= PAIR;
    }

    /// A return to `to` goes where the last pair says, if that is of this address. It passes no gate.
    fn pop(&self, frame: &mut Frame, el1: bool, to: u64) -> bool {
        let returns = &mut frame.gpr[usize::from(RETURNS)];
        let last = ((EMPTY - *returns) / PAIR).checked_sub(1);
        let Some(&(_, host)) = last
            .and_then(|last| self.returns[usize::from(el1)].get(last as usize))
            .filter(|pair| pair.0 == to)
        else {
            return false;
        };
        step();
        assert_eq!(
            self.check(host).0,
            to,
            "vCPU {} returns to other code",
            self.number
        );
        *returns += PAIR;
        frame.rip = host;
        true
    }

    /// The code that a branch to a register finds.
    fn look_up(&self, vcpu: &Vcpu, pc: u64) -> Option<u64> {
        let (ctx, shown, private) = (vcpu.private.ctx, &vcpu.shown, &vcpu.private);
        let (at, mask) = if ctx.has(Ctx::EL1) {
            (private.lookup, private.lookup_mask)
        } else {
            (shown.lookup, shown.lookup_mask)
        };
        let cache = &self.shared.cache;
        let first = cache.look_up_at(ctx, at, mask, pc);
        let second = || cache.look_up_second_at(shown.second, shown.second_mask, pc);
        first.or_else(|| (!ctx.has(Ctx::EL1)).then(second).flatten())
    }

    /// The unit that a jump to `at` gets to, which is that or the gate in front of it. An error is the ARM address behind
    /// a gate that is shut.
    fn pass(&self, mut at: u64) -> Result<u64, u64> {
        loop {
            // SAFETY: a gate's bytes, or a unit's. If the cache is wrong they are others by now, which `check` finds.
            let byte = |at: u64| unsafe { (at as *const u8).read_volatile() };
            let has = |at: u64, all: &[u8]| (at..).zip(all).all(|(at, its)| byte(at) == *its);
            let four = |at: u64| u32::from_le_bytes([0, 1, 2, 3].map(|n| byte(at + n)));
            let is_marked = |at: u64| {
                step();
                self.marks[(four(at) - MARKED) as usize].load(SeqCst) != 0
            };
            let (is_open, behind);
            if has(at, &[0x0f, 0xb6, 0x85]) {
                // A region's: movzx eax, byte ptr [rbp + the mark's place]; and al, the next one's; je the other gate
                let mut all = is_marked(at + 3);
                at += 7;
                while has(at, &[0x22, 0x85]) {
                    all &= is_marked(at + 2);
                    at += 6;
                }
                (is_open, behind) = (all, at);
            } else if has(at, &[0x80, 0xbd]) && byte(at + 6) == 0 {
                // cmp byte ptr [rbp + the mark's place], 0; jne the unit, or for one right in front of it, je the other part
                (is_open, behind) = (is_marked(at + 2), at + 7);
            } else {
                return Ok(at);
            }
            assert_eq!(byte(behind), 0x0f, "a gate");
            let next = behind + 6;
            let to = next.wrapping_add_signed(four(behind + 2).cast_signed().into());
            let (open, shut) = if byte(behind + 1) == 0x84 {
                (next, to)
            } else {
                (to, next)
            };
            step();
            if is_open {
                return Ok(open);
            }
            if !has(shut, &[0x80, 0xbd]) {
                // SAFETY: mov rax, the address: a part of the gate, written with it.
                return Err(unsafe { ((shut + 2) as *const u64).read_unaligned() });
            }
            // That of the page's own unit.
            at = shut;
        }
    }

    /// Runs units from the one at `frame.rip` on, until one asks for something.
    fn execute(&mut self, vcpu: &mut Vcpu, frame: &mut Frame) -> Left {
        let asks = |frame: &mut Frame, stub| {
            frame.rip += 1;
            Left::Stub(stub)
        };
        let idle = &self.guest.each[self.number].idle;
        loop {
            self.guest.each[self.number].held.store(true, SeqCst);
            step();
            self.guest.each[self.number].held.store(false, SeqCst);
            if self.guest.each[self.number].asked.swap(false, SeqCst) {
                return Left::Interrupted;
            }
            match self.pass(frame.rip) {
                Ok(unit) => frame.rip = unit,
                Err(pc) => {
                    frame.gpr[0] = pc;
                    return Left::Stub(Stub::Walk);
                }
            }
            // It was in the gate when it was to leave, and went on step by step.
            if frame.eflags & Frame::TRAP != 0 {
                frame.eflags &= !Frame::TRAP;
                return Left::Interrupted;
            }
            let (pc, host) = self.check(frame.rip);
            self.go_over(frame.rip);
            let region = Own::region(host);
            let el1 = vcpu.private.ctx.has(Ctx::EL1);
            if !el1 {
                let now = if frame.rip == host { pc } else { pc + 4 };
                let is_at = self.is_at.unwrap_or(now);
                assert_eq!(now, is_at, "vCPU {} went elsewhere", self.number);
            }
            let next = self.list.front().copied();
            let to = match next {
                Some(Do::Run(to) | Do::Branch(to)) => to,
                Some(Do::Loop(to)) if !el1 && pc == to => {
                    idle.store(true, SeqCst);
                    if self.is_last() {
                        self.list.pop_front();
                        idle.store(false, SeqCst);
                    } else {
                        wait();
                    }
                    continue;
                }
                Some(Do::Loop(to)) => to,
                Some(Do::Bl(to)) if !el1 => {
                    // Nobody comes back to the middle of a region.
                    if region.is_none() {
                        self.push(frame, el1, pc);
                    }
                    to
                }
                Some(Do::KernelBl(to)) if el1 => {
                    self.push(frame, el1, pc);
                    to
                }
                Some(Do::Ret(to) | Do::KernelRet(to))
                    if el1 == matches!(next, Some(Do::KernelRet(_))) =>
                {
                    if self.pop(frame, el1, to) {
                        if !el1 {
                            self.is_at = Some(to);
                        }
                        self.list.pop_front();
                        continue;
                    }
                    to
                }
                Some(Do::Unkept) => {
                    self.list.pop_front();
                    self.unkept = true;
                    continue;
                }
                Some(Do::Met) => {
                    self.list.pop_front();
                    // SAFETY: the vCPU is in the unit.
                    let origin = unsafe { self.shared.cache.origin(frame.rip) };
                    // Of EL1's own nobody asks for another.
                    if let Some(origin) = origin.filter(|_| !el1 && region.is_none()) {
                        self.shared.cache.met_unknown(&origin);
                        self.guest.has(Event::Met);
                    }
                    continue;
                }
                _ if !el1 => {
                    self.stops_in(vcpu.private.ctx, (pc, host));
                    if self.goes_by_itself(vcpu, frame, Ctx::EL1)
                        && let Some(to) = self.look_up(vcpu, KERNEL)
                    {
                        frame.rip = to;
                        continue;
                    }
                    if vcpu.private.ctx.has(Ctx::EL1) {
                        frame.gpr[0] = KERNEL;
                        return Left::Stub(Stub::Lookup);
                    }
                    return asks(frame, Stub::Svc);
                }
                None => return asks(frame, Stub::Hvc),
                Some(Do::Write(at, entry)) => {
                    self.list.pop_front();
                    self.guest.write(self.number, at, entry);
                    self.changes();
                    continue;
                }
                Some(Do::Code(frame)) => {
                    self.list.pop_front();
                    self.guest.cpus().write_code(self.number, frame);
                    self.changes();
                    continue;
                }
                Some(Do::Await(times)) => {
                    if self.guest.told.load(SeqCst) < times {
                        wait();
                    } else {
                        self.list.pop_front();
                    }
                    continue;
                }
                Some(tells @ (Do::Tell | Do::Start)) => {
                    self.list.pop_front();
                    self.guest.tell(&tells);
                    continue;
                }
                Some(Do::Bl(to) | Do::Ret(to) | Do::Call(to)) => to,
                Some(Do::Back(to)) => to + 4,
                Some(Do::KernelBl(_) | Do::KernelRet(_)) => unreachable!("both are done above"),
                Some(Do::Switch(to)) if self.may_switch => {
                    self.list.pop_front();
                    self.guest.cpus().program(self.number, to);
                    self.switched = Some(to);
                    continue;
                }
                Some(Do::Program(_) | Do::Switch(_)) => return asks(frame, Stub::SysWrite),
                Some(Do::Tlbi(..)) => return asks(frame, Stub::Tlbi),
                Some(Do::Dsb) => return asks(frame, Stub::DsbIsh),
                Some(Do::Sleep(_) | Do::Region(_) | Do::Wide(_) | Do::Stops | Do::Split(..)) => {
                    return asks(frame, Stub::Wfi);
                }
            };
            if !matches!(next, Some(Do::Loop(_))) {
                self.list.pop_front();
            }
            let calls = matches!(next, Some(Do::Call(_) | Do::KernelBl(_) | Do::KernelRet(_)));
            if !el1 || !calls {
                self.is_at = Some(to);
            }
            if el1 && !calls && !self.goes_by_itself(vcpu, frame, Ctx(0)) {
                self.to = to;
                frame.gpr[0] = to;
                return asks(frame, Stub::Eret);
            }
            let branches = matches!(next, Some(Do::Branch(_)));
            let mut jumps = JUMPS.iter().filter(|_| !el1 && !branches);
            if let Some(jump) = jumps.find(|jump| to == pc + jump.1) {
                // The next one's code, its gate or, if the jump is not linked, a stub that asks for the link.
                let next = Own::jump(host + u64::from(jump.0));
                if region.is_some_and(|region| region.contains(&next)) {
                    // To another page of it. No gate is there.
                    frame.rip = next;
                    step();
                    self.guest.has(Event::InRegion);
                    let (its_pc, _) = self.check(next);
                    assert_eq!(its_pc, to, "vCPU {} is elsewhere", self.number);
                    continue;
                }
                if let Some(stub) = Own::called(next) {
                    frame.rip = next + u64::from(STUB_LEN);
                    return Left::Stub(stub);
                }
                frame.rip = next;
                continue;
            }
            // A region of the model has no guesses of its own.
            if !el1 && branches && region.is_none() {
                frame.rip = host;
                match Own::branch(&mut frame.rip, to) {
                    Goes::There => continue,
                    Goes::Asks(stub) => {
                        if stub == Stub::Site {
                            let (site, at) = (SiteId(frame.rip), At(self.stubs));
                            let _ = self.shared.cache.guess(site, to, &at);
                            frame.gpr[0] = to;
                        }
                        return Left::Stub(stub);
                    }
                    Goes::Looks => {}
                }
            }
            let found = self.look_up(vcpu, to);
            let found = found.or_else(|| {
                let comes_back = el1 && !calls;
                comes_back.then(|| self.stopped_at(vcpu.private.ctx, to))?
            });
            let Some(found) = found else {
                frame.gpr[0] = to;
                return Left::Stub(Stub::Lookup);
            };
            frame.rip = found;
        }
    }

    /// The monitor asks at each `TLBI` whether the `dsb` would have nobody to wait for. Here every other one does.
    fn finish_early(&mut self) {
        if self.list.len() % 2 == 0 && self.codes.finish_alone(self.shared) {
            assert!(!self.codes.unfinished(), "something is left for the `dsb`");
        }
    }

    fn el1(vcpu: &mut Vcpu) -> Next {
        vcpu.private.ctx = Ctx::EL1;
        Next::Goto(KERNEL)
    }
}

/// The work that any vCPU may do for the others, or one that [`HELPS`].
struct Helper<'a> {
    guest: &'a Guest,
    shared: &'a Shared,
    /// That of [`At`].
    stubs: u64,
}

fn key_of(&(frame, va_page): &(u64, u64)) -> Key {
    Key {
        frame: cache::frame(frame, PAGE_WORDS),
        va_page,
        ctx: Ctx(0),
    }
}

impl Helper<'_> {
    /// Whether it was such work, and how that went.
    fn does(&self, does: &Do) -> Option<Result<(), PlaceError>> {
        match does {
            Do::Region(pages) => Some(self.place_region(pages)),
            Do::Wide(pages) => Some(self.place_region(pages)),
            Do::Stops => {
                self.put_stops();
                Some(Ok(()))
            }
            &Do::Split(frame, va_page) => {
                let _: bool = self.shared.cache.split_at(&key_of(&(frame, va_page)), 1);
                Some(Ok(()))
            }
            _ => None,
        }
    }

    /// All that one does who does nothing else. The cache doesn't know of it.
    fn goes_through(&self, list: &[Do]) {
        for does in list {
            step();
            match does {
                &Do::Await(times) => {
                    while self.guest.told.load(SeqCst) < times {
                        wait();
                    }
                }
                Do::Tell | Do::Start => self.guest.tell(does),
                _ => match self.does(does) {
                    Some(Err(PlaceError::Overtaken)) => self.guest.has(Event::Refused),
                    Some(_) => {}
                    None => unreachable!("{does:?} is a vCPU's to do"),
                },
            }
        }
    }

    /// As the monitor does with one from the file, or that it has just made: it may be refused.
    fn place_region(&self, pages: &[(u64, u64)]) -> Result<(), PlaceError> {
        let cache = &self.shared.cache;
        let since = cache.now();
        let mut words = Vec::new();
        for &(frame, _) in pages {
            step();
            let code = u32::from(self.guest.cpus().code(frame)) << 5;
            words.resize(words.len() + PAGE_WORDS, SVC | code);
        }
        step();
        let distance = |page: &(u64, u64)| page.1.wrapping_sub(pages[0].1).cast_signed();
        let distances: Vec<i64> = pages.iter().map(distance).collect();
        let mut unit = Unit::default();
        One::region(&distances, &mut unit);
        let image = Image::new(&unit, &words).expect("a region");
        let keys: Vec<Key> = pages.iter().map(key_of).collect();
        let placed = cache.place_region(&keys, since, &image, &At(self.stubs));
        placed.map(|_| ())
    }

    /// As a vCPU without work does it, a page at a time. Each word is said to be a branch to itself.
    fn put_stops(&self) {
        /// `cbz x0, .`
        const BRANCH: u32 = 0xb400_0000;
        let cache = &self.shared.cache;
        let mut last = None;
        while let Some(key) = cache.next_page(last.as_ref()) {
            if key.ctx == Ctx(0) {
                cache.go_by(&key, &mut step);
                self.guest.stopped.fetch_add(1, SeqCst);
                let words = [BRANCH; PAGE_WORDS];
                cache.stop_at_ways(&key, &words, [&Words::NONE; 2], &mut step);
            }
            last = Some(key);
        }
    }
}

impl Host for Own<'_> {
    unsafe fn enter(&mut self, vcpu: &mut Vcpu, frame: &mut Frame) -> Left {
        self.may_switch = !self.codes.has_spaces_own();
        self.go_in();
        if self.others() != self.since {
            self.guest.has(Event::Overtaken);
        }
        let left = self.execute(vcpu, frame);
        self.since = self.others();
        // The host may put it off its CPU anywhere in the monitor.
        self.guest.each[self.number].held.store(true, SeqCst);
        self.shared.cache.come_out(self.number);
        self.catch_up(vcpu);
        left
    }

    fn empty_returns(&self, _: bool) -> u64 {
        EMPTY
    }

    fn space(&mut self, vcpu: &Vcpu) -> SpaceId {
        let is_exact = !vcpu.private.ctx.has(Ctx::EL1);
        self.codes.space(self.shared, &self.regime, is_exact)
    }

    fn code_page(&mut self, vcpu: &Vcpu, va: u64) -> Result<CodePage, Fault> {
        let el0 = !vcpu.private.ctx.has(Ctx::EL1);
        let mut around = self.around();
        let may_run = |leaf: &mmu::Leaf| leaf.check(Access::Fetch, el0, false);
        let page = self
            .codes
            .page(&self.regime, &mut around, (va, el0), may_run);
        page.map_err(|fault| Fault(fault.status().into()))
    }

    fn look(&mut self, pages: &mut [Asked]) {
        let mut around = self.around();
        self.codes
            .look(self.shared, &self.regime, &mut around, pages);
    }

    fn compare(&mut self, looks: &mut [Look]) {
        let mut around = self.around();
        self.codes
            .compare(self.shared, &self.regime, &mut around, looks);
    }

    fn copy_code(
        &mut self,
        _: &Vcpu,
        page: &CodePage,
        to: &mut [u32; PAGE_WORDS],
    ) -> Result<(), Fault> {
        self.guest.copy(page.frame, to);
        Ok(())
    }

    fn exception(&mut self, vcpu: &mut Vcpu, exception: Exception) -> Next {
        match exception {
            Exception::Svc(_) => Own::el1(vcpu),
            Exception::Eret => {
                vcpu.private.ctx = Ctx(0);
                Next::Goto(self.to)
            }
            Exception::Fetch(_) => {
                assert!(vcpu.cpu.pc < KERNEL, "the kernel's page is gone");
                if let Some(Do::Loop(_)) = self.list.front() {
                    self.list.pop_front();
                }
                Own::el1(vcpu)
            }
            Exception::Hvc(_) => {
                assert!(self.list.is_empty(), "{:?} is left", self.list);
                Next::Leave
            }
            _ => unreachable!("{exception:?}"),
        }
    }

    fn data_fault(&mut self, _: &mut Vcpu, _: u32, _: u64, _: bool) -> AfterFault {
        unreachable!("no unit has an access")
    }

    fn sys_read(&mut self, _: &mut Vcpu, _: SysReg) -> Option<u64> {
        None
    }

    fn sys_write(&mut self, vcpu: &mut Vcpu, _: SysReg, _: u64) -> Option<Next> {
        let Some(Do::Program(to) | Do::Switch(to)) = self.list.pop_front() else {
            return None;
        };
        step();
        self.guest.cpus().program(self.number, to);
        self.follow(vcpu, to);
        // As the monitor does after such a write.
        Some(Next::Goto(vcpu.cpu.pc.wrapping_add(4)))
    }

    fn maintain(&mut self, vcpu: &mut Vcpu, _: u32, _: u64) -> Next {
        let Some(Do::Tlbi(drop, all)) = self.list.pop_front() else {
            unreachable!("another list");
        };
        let all = all == All::Cpus;
        // Real ones do so at a `TLBI` of all, and as they sleep.
        self.guest.keep(self.number);
        step();
        self.guest.cpus().tlbi(self.number, drop, all);
        self.changes();
        let op = match drop {
            Drop::Line(frame) => {
                let guest = self.guest;
                self.codes.name(self.shared, frame, |from, words| {
                    guest.copy(cache::frame(from, PAGE_WORDS), words);
                    true
                });
                self.finish_early();
                return Next::Resume;
            }
            Drop::Code(frame) => {
                self.codes.queue(self.shared.cache.drop_frame(frame));
                self.finish_early();
                return Next::Resume;
            }
            Drop::All => Op::All,
            Drop::Asid(asid) => Op::Space(asid),
            Drop::Page { va, asid, .. } => Op::Range {
                asid,
                va,
                len: PAGE,
            },
            Drop::Pages { va, count, asid } => Op::Range {
                asid,
                va,
                len: count * PAGE,
            },
        };
        if all {
            step();
            self.guest.tlbis.fetch_add(1, SeqCst);
        }
        let (mut around, ready) = (self.around(), &mut vcpu.private.ready[0]);
        self.codes
            .unmap(self.shared, &self.regime, &mut around, (op, all), ready);
        self.finish_early();
        Next::Resume
    }

    fn synchronize(&mut self, _: &mut Vcpu, _: u32) -> Next {
        self.list.pop_front();
        let guest = self.guest;
        self.codes.work_off(self.shared, |from, words| {
            guest.copy(cache::frame(from, PAGE_WORDS), words);
            true
        });
        let behind = self.codes.behind(self.shared);
        if behind != 0 {
            self.guest.has(Event::Waits);
        }
        self.call(behind);
        let mut around = self.around();
        self.codes.finish(self.shared, &mut around, behind);
        self.guest.cpus().done(self.number);
        self.guest.keep(self.number);
        Next::Resume
    }

    fn wait(&mut self, _: &mut Vcpu, _: u32) -> Next {
        let does = self.list.pop_front();
        let Some(Do::Sleep(times)) = does else {
            let helper = Helper {
                guest: self.guest,
                shared: self.shared,
                stubs: self.stubs,
            };
            let done = does.and_then(|does| helper.does(&does));
            assert!(done.is_some(), "another list");
            return Next::Resume;
        };
        self.shared.cache.away(self.number);
        while self.guest.told.load(SeqCst) < times {
            wait();
        }
        self.shared.cache.quiet(self.number);
        Next::Resume
    }

    fn interrupted(&mut self, _: &mut Vcpu) -> Next {
        Next::Resume
    }

    fn call_others(&mut self) {
        self.call(!(1 << self.number));
    }
}

impl Memory for Own<'_> {
    fn read(&mut self, _: &Vcpu, va: u64, _: &mut [u8]) -> Result<(), u64> {
        Err(va)
    }

    fn write(&mut self, _: &Vcpu, va: u64, _: &[u8]) -> Result<(), u64> {
        Err(va)
    }

    fn exchange(&mut self, _: &Vcpu, _: u64, _: usize, _: u128, _: u128) -> Result<u128, Undone> {
        Err(Undone::Unknown)
    }
}

/// Makes a unit of two instructions, which do the same.
struct One;

impl One {
    /// Of the first instructions of some pages, which are so many bytes from the first one. A jump from one to another stays in it.
    fn region(distances: &[i64], out: &mut Unit) {
        out.entries.push(EntryPoint { word: 0, host: 0 });
        for (n, &at) in (0..).zip(distances) {
            let (piece, first) = (n * PIECE, n * PAGE_WORDS as u32);
            out.used.push(first..first + 2);
            let rows = [(0, first), (SECOND, first + 1)];
            out.side.extend(rows.map(|(host, word)| Row {
                host: piece + host,
                word,
                len: 1,
                flags: FlagsAt::Saved,
                map: MapId::PLAN,
                commit: u16::MAX,
                enter: false,
            }));
            out.code.extend([IN_REGION, distances.len() as u8, n as u8]);
            for (host, by) in JUMPS {
                out.code.resize((piece + host) as usize, IN_REGION);
                let target = at + by.cast_signed();
                let other = (0..).zip(distances).find(|&(_, &at)| at == target);
                let to = if let Some((other, _)) = other {
                    (other * PIECE).wrapping_sub(piece + host + JUMP_LEN)
                } else {
                    out.exits.push(Exit {
                        host: piece + host,
                        target,
                        stays: false,
                    });
                    0
                };
                out.code.push(JMP);
                out.code.extend(to.to_le_bytes());
            }
            out.relocs.push(Reloc::GuestPc {
                at: piece + ITS_PC,
                add: at,
            });
            out.code.extend([0; 8]);
        }
    }

    /// Of code that is this word. Where stops may be, the unit has other bytes than those of other code.
    fn unit(entry: u32, word: u32, out: &mut Unit) {
        const NOP: u8 = 0x90;
        out.used.push(entry..entry + 2);
        out.entries.push(EntryPoint {
            word: entry,
            host: 0,
        });
        // The second does what the first does, for who comes back to the middle.
        out.side
            .extend([(0, entry), (SECOND, entry + 1)].map(|(host, word)| Row {
                host,
                word,
                len: 1,
                flags: FlagsAt::Saved,
                map: MapId::PLAN,
                commit: u16::MAX,
                enter: host == SECOND,
            }));
        for (host, by) in JUMPS {
            out.code.resize(host as usize, NOP);
            out.exits.push(Exit {
                host,
                target: i64::from(entry) * 4 + by.cast_signed(),
                stays: false,
            });
            out.code.extend([JMP, 0, 0, 0, 0]);
        }
        out.relocs.push(Reloc::GuestPc {
            at: ITS_PC,
            add: i64::from(entry) * 4,
        });
        out.code.extend([0; 8]);
        out.code.resize(SITE as usize, NOP);
        out.relocs.push(Reloc::Site { at: SITE + 1 });
        out.code.extend([JMP, 0, 0, 0, 0, NOP]);
        for host in [0, SECOND] {
            out.code[host as usize] = 0x40 | (word >> 5) as u8 & 7;
        }
    }
}

impl Translate for One {
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        _: Ctx,
        _: &Hints<'_>,
        _: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool {
        One::unit(entry, words[entry as usize], out);
        true
    }

    fn operate(&mut self, _: u16, _: &mut Cpu, _: u32) {}

    fn access(&mut self, _: u16, _: &mut Vcpu, _: u32, _: &mut dyn Host) -> Result<(), Undone> {
        Err(Undone::Unknown)
    }

    fn reach(&mut self, _: &Vcpu, _: u32) -> Option<Reach> {
        None
    }
}

/// Every stub but one at this address, which nobody goes to.
struct At(u64);

impl Addresses for At {
    fn stub(&self, stub: Stub, _: Ctx) -> Option<u64> {
        Some(self.0 + if stub == Stub::Site { ASKS } else { 0 })
    }
    fn known(&self, _: u32, _: Ctx) -> Option<u64> {
        None
    }
    fn gates(&self, _: Ctx) -> Option<Gates> {
        Some(Gates {
            marks: MARKED,
            walk: self.0,
        })
    }
}

#[repr(C, align(64))]
#[derive(Clone)]
struct Line([u8; 64]);

/// Memory for an area, which ends with `lines`.
fn area(lines: &mut Vec<Line>, bytes: usize) -> Area {
    *lines = vec![Line([0; 64]); bytes.div_ceil(64)];
    let write = NonNull::from(lines.as_mut_slice()).cast::<u8>();
    // SAFETY: the caller has the area dropped before `lines`, which nobody else uses.
    unsafe { Area::new(write, write.as_ptr() as u64, lines.len() * 64) }.unwrap()
}

/// The mark of run 0.
const MARKED: u32 = 0x1000;

/// A vCPU's, none of which is set. They are there for good, so the next run has them again.
struct Marks(&'static MarkSet);

static UNUSED: Mutex<Vec<&'static MarkSet>> = Mutex::new(Vec::new());

impl Marks {
    fn unused() -> Marks {
        let unused = UNUSED.lock().unwrap_or_else(PoisonError::into_inner).pop();
        Marks(unused.unwrap_or_else(|| {
            let marks: Vec<AtomicU8> = (0..MARKS).map(|_| AtomicU8::new(0)).collect();
            let marks: &'static [AtomicU8] = Vec::leak(marks);
            marks.first_chunk().expect("as many")
        }))
    }
}

impl core::ops::Drop for Marks {
    fn drop(&mut self) {
        // The lowest numbers go first, and there is no room for as many units.
        for mark in &self.0[..1024] {
            mark.store(0, Relaxed);
        }
        let mut unused = UNUSED.lock().unwrap_or_else(PoisonError::into_inner);
        unused.push(self.0);
    }
}

/// A cache with room for so many units of EL0, and an address in reach of them. The memory has to outlive it.
fn shared(memory: &mut [Vec<Line>; 4], units: usize, marks: &[Marks]) -> (Shared, u64) {
    let table = ENTRIES as usize * size_of::<Entry>();
    let [code, lookup, kernel, kernel_lookup] = memory;
    let user = Level {
        code: area(code, units * UNIT),
        // Each has a second one behind it.
        tables: area(lookup, 2 * table),
    };
    let link = user.code.start();
    let kernel = Level {
        code: area(kernel, KERNEL_UNITS * UNIT),
        tables: area(kernel_lookup, table),
    };
    let sets = marks.iter().map(|marks| marks.0).collect();
    let waits = cache::Waits {
        name: || cache::Waits::ANYBODY,
        pause: |_| wait(),
        ..cache::Waits::SPINNING
    };
    let cache = Cache::new_for(user, kernel, marks.len(), ENTRIES, waits);
    (Shared::new(cache.backed(ENTRIES).marking(sets)), link)
}

/// Runs a history in one order, as [`turns::run`] does. It panics where a vCPU runs what it may not.
pub(crate) fn run(history: &History, choice: Choice, all_are_few: bool) -> Went {
    cache::orders::ask(step, turns::few);
    let mut words = history.words.clone();
    words.insert(KERNEL_ROOT, tlb::table(KERNEL_TABLE));
    // Global, and EL1's alone to run.
    words.insert(KERNEL_TABLE, KERNEL_FRAME | 1 << 54 | 1 << 10 | 3);
    let all = history.cpus.len();
    let programs: Vec<Program> = history.cpus.iter().map(|cpu| cpu.0).collect();
    let count = programs.iter().take_while(|&&its| its != HELPS).count();
    let (programs, helpers) = programs.split_at(count);
    assert!(helpers.iter().all(|&its| its == HELPS), "they are the last");
    let guest = Guest {
        cpus: Mutex::new(Cpus::new(words, programs)),
        each: (0..all).map(|_| Each::default()).collect(),
        told: AtomicUsize::new(0),
        events: AtomicU32::new(0),
        changes: AtomicU64::new(0),
        stopped: AtomicU64::new(0),
        ran: Mutex::default(),
        tlbis: AtomicU64::new(0),
        kept: Mutex::default(),
    };
    let mut memory = [const { Vec::new() }; 4];
    let marks: Vec<_> = (0..count).map(|_| Marks::unused()).collect();
    let (shared, link) = shared(&mut memory, history.units, &marks);
    let plan = Plan::new(Features::default());
    let tasks = history.cpus.iter().enumerate().map(|(number, cpu)| {
        let (guest, shared, plan) = (&guest, &shared, &plan);
        let marks = marks.get(number).map(|marks| marks.0);
        let task = move || {
            let Some(marks) = marks else {
                let helper = Helper {
                    guest,
                    shared,
                    stubs: link,
                };
                helper.goes_through(&cpu.1);
                guest.each[number].idle.store(true, SeqCst);
                return;
            };
            let vcpu = &mut *Box::new(Vcpu::RESET);
            let mut own = Own {
                number,
                marks,
                guest,
                shared,
                regime: regime(cpu.0),
                codes: Codes::new(number),
                list: cpu.1.iter().copied().collect(),
                to: 0,
                returns: [const { Vec::new() }; 2],
                told: Moment::default(),
                unkept: false,
                stops: BTreeMap::new(),
                is_at: None,
                stubs: link,
                own: 0,
                since: 0,
                may_switch: false,
                switched: None,
            };
            vcpu.private.ctx = Ctx::EL1;
            vcpu.cpu.pc = KERNEL;
            let at = At(link);
            let mut runtime = Runtime::new(&shared.cache, &at, plan, number);
            let stopped = runtime.run(vcpu, &mut own, &mut One);
            assert_eq!(stopped, Stopped::Left);
            guest.each[number].idle.store(true, SeqCst);
        };
        Box::new(task) as Box<dyn FnOnce() + '_>
    });
    let ran = turns::run(choice, all_are_few, tasks.collect());
    let cache = &shared.cache;
    if cache.taken_over() != 0 {
        guest.has(Event::Moved);
    }
    let events = guest.events.load(Relaxed);
    let flaw = cache.look_over_all(&At(link));
    assert_eq!(flaw, None, "a unit when all is done");
    assert_eq!(cache.look_over_marks(), None, "a mark then");
    // It is so small that one look goes through all of it.
    assert_eq!(cache.look_over_table(Ctx(0), 0), None, "a table then");
    Went { ran, events }
}

/// No history can have this: with the MMU off there is no code for EL1 to come to, and the other registers never change.
#[test]
fn what_is_global_is_found_again_where_tables_mean_something_else() {
    const ROOT: u64 = 0x100_0000;
    const LAST: u64 = 0x200_0000;
    const FRAME: u64 = 0x300_0000;
    let program = (1, ROOT);
    let before = registers(program);
    let off = Registers { sctlr: 0, ..before };
    // SCTLR.WXN: what can be written doesn't run.
    let writable = Registers {
        sctlr: before.sctlr | 1 << 19,
        ..before
    };
    // TCR.T0SZ: addresses of one bit less. TCR.EPD0: no walks for them.
    let narrow = Registers {
        tcr: before.tcr + 1,
        ..before
    };
    let none = Registers {
        tcr: before.tcr | 1 << 7,
        ..before
    };
    // What is global is another program's as well.
    let other = registers((2, ROOT + PAGE));
    let changes = [
        (other, true),
        (off, false),
        (writable, false),
        (narrow, false),
        (none, false),
    ];
    for (after, stays) in changes {
        let words = [(ROOT, tlb::table(LAST)), (LAST, tlb::page(FRAME, true))];
        let guest = Guest {
            cpus: Mutex::new(Cpus::new(words.into(), &[program])),
            each: vec![Each::default()],
            told: AtomicUsize::new(0),
            events: AtomicU32::new(0),
            changes: AtomicU64::new(0),
            stopped: AtomicU64::new(0),
            ran: Mutex::default(),
            tlbis: AtomicU64::new(0),
            kept: Mutex::default(),
        };
        let mut memory = [const { Vec::new() }; 4];
        let marks = [Marks::unused()];
        let (shared, link) = shared(&mut memory, 4, &marks);
        let has = || marks[0].0.iter().any(|mark| mark.load(SeqCst) != 0);
        let mut unit = Unit::default();
        One::unit(0, SVC, &mut unit);
        let image = Image::new(&unit, &[SVC; PAGE_WORDS]).unwrap();
        let key = Key {
            frame: cache::frame(FRAME, PAGE_WORDS),
            va_page: 0,
            ctx: Ctx(0),
        };
        let mut around = Waits { guest: &guest };
        let regimes = [before, after].map(|registers| Regime::new(&registers).unwrap());
        let mut codes = Codes::new(0);
        codes.space(&shared, &regimes[0], true);
        let since = shared.cache.now();
        let placed = shared.cache.place(key, since, None, &image, &At(link));
        assert!(placed.is_ok());
        // What the table says is noted when the vCPU looks at the run again.
        for _ in 0..2 {
            let common = SpaceId::COMMON..=SpaceId::COMMON;
            let _: Moment = shared.cache.forget(Some(0), common, 0..=u64::MAX);
            let look = |pages: &mut [Asked]| codes.look(&shared, &regimes[0], &mut around, pages);
            assert!(shared.cache.find(0, &key, 0, since, look).is_some());
            assert!(has());
        }
        let mut ready = Ready::NOT;
        codes.follow(&shared, (&regimes[0], &regimes[1]), &mut ready);
        assert_eq!(has(), stays, "{after:x?}");
        // Nor by what a table said, as that says it still.
        let mut walks = Followed {
            of: (&mut codes, &shared, &regimes[1], &mut around),
            looked: false,
        };
        let _: Option<Found> = shared.cache.find_by(0, &key, 0, since, &mut walks);
        assert_eq!(walks.looked, !stays, "{after:x?}");
    }
}

/// A vCPU's walks after its registers have changed, and whether it looked at a page.
struct Followed<'a> {
    of: (&'a mut Codes, &'a Shared, &'a Regime, &'a mut Waits<'a>),
    looked: bool,
}

impl Walks for Followed<'_> {
    fn look(&mut self, pages: &mut [Asked]) {
        let (codes, shared, regime, around) = &mut self.of;
        codes.look(shared, regime, *around, pages);
        self.looked = true;
    }

    fn compare(&mut self, looks: &mut [Look]) {
        let (codes, shared, regime, around) = &mut self.of;
        codes.compare(shared, regime, *around, looks);
    }
}

/// What a table said is said again only by the same table with the same rights above it, and the same word for every page.
#[test]
fn a_table_says_the_same_as_long_as_its_entries_and_the_rights_above_it_stay() {
    const ROOT: u64 = 0x10_0000;
    const LAST: u64 = 0x20_0000;
    const FRAME: u64 = 0x30_0000;
    const NEXT: u64 = FRAME + PAGE;
    /// Of an entry that leads to a table: EL0 runs nothing there.
    const NO_EL0: u64 = 1 << 60;
    let program = (1, ROOT);
    let regime = Regime::new(&registers(program)).unwrap();
    let to_last = tlb::table(LAST);
    let entries = [FRAME, NEXT].map(|frame| tlb::page(frame, true));
    let words = [(ROOT, to_last), (LAST, entries[0]), (LAST + 8, entries[1])];
    let guest = Guest {
        cpus: Mutex::new(Cpus::new(words.into(), &[program])),
        each: vec![Each::default()],
        told: AtomicUsize::new(0),
        events: AtomicU32::new(0),
        changes: AtomicU64::new(0),
        stopped: AtomicU64::new(0),
        ran: Mutex::default(),
        tlbis: AtomicU64::new(0),
        kept: Mutex::default(),
    };
    let mut around = Waits { guest: &guest };
    let mut codes = Codes::new(0);
    let pages = [(0, FRAME), (PAGE, NEXT)].map(|(va_page, frame)| Key {
        frame: cache::frame(frame, PAGE_WORDS),
        va_page,
        ctx: Ctx(0),
    });
    let mut pages = pages.map(Asked::new);
    let mut memory = [const { Vec::new() }; 4];
    let marks = [Marks::unused()];
    let (shared, _) = shared(&mut memory, 4, &marks);
    codes.look(&shared, &regime, &mut around, &mut pages);
    let entries_of = pages.map(|page| page.entry.unwrap());
    let [first, other] = entries_of;
    assert_eq!((first.table, first.at, other.at), (other.table, 0, 1));
    let says = Arc::new(Says {
        means: Some(first.means),
        user: true,
        is_own: false,
        tables: vec![Arc::new(OfTable::new(
            0,
            first.table,
            entries_of.map(|entry| (entry.at, entry.says)).into(),
        ))],
        blocks: Vec::new(),
    });
    let mut now = |at, entry| {
        guest.write(0, at, entry);
        // The first look behind that notes the page's word, if it is as before. This one says what it was.
        guest.keep(0);
        codes.compare(&shared, &regime, &mut around, &mut [Look::new(&says)]);
        let mut look = [Look::new(&says)];
        codes.compare(&shared, &regime, &mut around, &mut look);
        look[0].is_same
    };
    // The kernel's own bits of an entry say nothing.
    assert_eq!(now(LAST + 8, entries[1] | 1 << 55), Some(true));
    assert_eq!(now(LAST + 8, tlb::page(FRAME, true)), Some(false));
    assert_eq!(now(LAST + 8, 0), Some(false));
    assert_eq!(now(LAST + 8, entries[1]), Some(true));
    assert_eq!(now(ROOT, to_last | NO_EL0), None);
    assert_eq!(now(ROOT, 0), None);
    assert_eq!(now(ROOT, to_last), Some(true));
    // Of code that the kernel has for one ASID alone the vCPU knows as if it had looked at the pages, and loses it with the ASID.
    let mut has_own = |entry, is_own| {
        guest.write(0, LAST + 8, entry);
        let kernels = Says {
            user: false,
            is_own,
            ..(*says).clone()
        };
        let mut look = [Look::new(&Arc::new(kernels))];
        codes.compare(&shared, &regime, &mut around, &mut look);
        codes.has_own()
    };
    assert!(!has_own(entries[1], false));
    assert!(!has_own(0, true));
    assert!(has_own(entries[1], true));
    // A page of a larger mapping of the kernel's, which no table of the last level has.
    const BLOCK: u64 = 0x400_0000;
    guest.write(0, ROOT + 8, tlb::block(BLOCK, true));
    let its = Key {
        frame: cache::frame(BLOCK + PAGE, PAGE_WORDS),
        va_page: (1 << 25) + PAGE,
        ctx: Ctx::EL1,
    };
    let mut page = [Asked::new(its)];
    codes.look(&shared, &regime, &mut around, &mut page);
    let [page] = page;
    assert!(page.entry.is_none());
    let by = page.found.unwrap();
    let kernels = Arc::new(Says {
        user: false,
        blocks: vec![(its, by)],
        ..(*says).clone()
    });
    let mut now = |at, entry| {
        guest.write(0, at, entry);
        let mut look = [Look::new(&kernels)];
        codes.compare(&shared, &regime, &mut around, &mut look);
        look[0].is_same
    };
    assert_eq!(now(ROOT + 8, tlb::block(BLOCK, true)), Some(true));
    assert_eq!(now(ROOT + 8, tlb::block(BLOCK, false)), Some(false));
    assert_eq!(now(ROOT + 8, tlb::block(2 * BLOCK, true)), Some(false));
    assert_eq!(now(ROOT + 8, 0), Some(false));
    assert_eq!(now(ROOT + 8, tlb::block(BLOCK, true)), Some(true));
    // Its table is another one, so the block isn't asked for.
    assert_eq!(now(ROOT, 0), None);
}
