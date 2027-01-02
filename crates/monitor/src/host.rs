//! The machine around translated code: what the runtime asks of the monitor, for one vCPU.
//!
//! Memory, through the ARM page tables, is here. What a kernel sees of its CPU is
//! [`system`](crate::system)'s.
use alloc::boxed::Box;
use alloc::vec;
use core::convert::Infallible;
use core::hint::cold_path;
use core::mem::replace;
use core::sync::atomic::{
    AtomicBool, AtomicU32,
    Ordering::{Acquire, Relaxed, SeqCst},
};

use ::suspend::Parked;
use a64::{Inst, Reg, SysOp};
use by_hand::{Plain, Translator};
use cache::store::{Begins, Kept};
use cache::{Asked, Cache, Look, Moment, Origin, UnitId};
use el1::psci::{self, Call, Switch};
use el1::{Effect, Place, Trap};
use mmu::{Access, Failed, Filled, Half, Key, Leaf, Op, Refused, Regime, Registers, Shadow};
use regret::Bound;
use runtime::{
    AfterFault, Aside, CodePage, Exception, Fault, Frame, Homes, Host, Left, Memory, Next,
    PAGE_WORDS, Part, Runtime, Stopped, SysReg, Translate, Undone,
};
use state::{Plan, Private, Vcpu, wide::Layout};
use unit::{Ctx, SpaceId};

use crate::aes::Quick;
use crate::codes::{Around, Codes, Shared};
use crate::counts::{Target, What};
use crate::guest::Piece;
use crate::kicks::{Kick, Late, Sum};
use crate::lock::Once;
use crate::shares::{self, Shares};
use crate::suspend;
use crate::system::{self, Said, System};
use crate::tables::{self, Here};
use crate::tried::Tried;
use crate::vcpus::{self, El};
use crate::{
    aes, alone, apart, apic, better, code, codes, counts, guest, heap, hearing, hot, idle, log,
    minute, noted, own, patience, percpu, stands, start, store, way, x86,
};

/// What all vCPUs share.
struct Machine {
    codes: Shared,
    plan: Plan,
    /// Its map.
    homes: cache::Homes,
    /// The translation file, where the VMM keeps one. By a reference: it's some 3 KiB, and [`make`] would have it on its stack, more than once.
    /// And not in a static of its own: with an address that the compiler knows it makes [`run`]'s frame larger by 1,776 bytes, under all else.
    kept: &'static Kept<'static>,
}

static MACHINE: Once<Machine> = Once::new();

/// The units at hand, and those of earlier starts.
pub(crate) fn kept() -> &'static Kept<'static> {
    MACHINE.get().kept
}

#[cfg(any(feature = "counts", feature = "selftest"))]
pub(crate) fn cache_tally() -> cache::Tally {
    cache().tally()
}

/// Entries of a lookup table, 1 MiB: the kernel jumps to tens of thousands of places, and programs together to as many in the
/// libraries.
const LOOKUP_ENTRIES: u32 = 1 << 16;

/// The walk led to where there is no memory: ARM's code for an external abort.
const NO_MEMORY: Fault = Fault(0b01_0000);
/// An x86 page.
const PAGE: u64 = 4096;

/// Where the firmware is in ARM's physical addresses as Apple's virtual machines lay them out, which macOS boots on.
/// Other machines have theirs elsewhere, as at 0 for UEFI.
const APPLES_FIRMWARE: u64 = 1 << 20;

/// How often a vCPU has done `sev`.
static EVENTS: AtomicU32 = AtomicU32::new(0);

/// Each vCPU's.
static KICKS: [Kick; abi::MAX_CPUS as usize] = [const { Kick::new() }; abi::MAX_CPUS as usize];
/// How late those are, if the host doesn't tell who has no CPU.
static LATE: Late = Late::new();
/// From a kick to who was kicked, for those that watched for it alone, and for those that slept.
pub(crate) static HANDED: [Sum; 2] = [const { Sum::new() }; 2];

/// The vCPUs may look at their switches.
static MADE: AtomicBool = AtomicBool::new(false);
/// The VMM knows that the monitor is ready. A vCPU that goes on from a state may run ARM code before that.
pub(crate) static TOLD: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_made() -> bool {
    MADE.load(SeqCst)
}

/// Makes the shared part, and lets the vCPUs go on. The first one calls it once, on the monitor's own tables.
// By itself, or its frame would be a part of `start::main`'s, which all that this vCPU ever does runs on.
#[inline(never)]
pub(crate) fn make() {
    // SAFETY: the machine's one cache.
    let Some([user, kernel]) = (unsafe { code::levels() }) else {
        log::crash(format_args!("the code cache's memory is of no use"))
    };
    let cpus = start::boot().cpus as usize;
    tables::make(cpus);
    let saved = suspend::state();
    let begins = saved.map_or(Begins::Anew, |_| Begins::FromAState);
    system::make(saved.map(|saved| saved.shown()));
    let firmware = start::boot().firmware;
    let plan = if start::boot().is_wide() {
        Plan::for_wide(percpu::features())
    } else if firmware.len != 0 && firmware.at == APPLES_FIRMWARE {
        Plan::for_macos(percpu::features())
    } else {
        Plan::new(percpu::features())
    };
    assert!(plan.map.x[31] == way::SP_HOME, "SP is not in r11");
    log::log!("monitor: register plan {}", plan.id);
    if let Some([heap, code]) = start::divided() {
        let mib = |bytes: u64| bytes >> 20;
        log::log!(
            "monitor: {} MiB of memory for translated code, {} for all else",
            mib(code),
            mib(heap)
        );
    }
    let rest = heap::left() * PAGE;
    if !shares::is_enough(rest, cpus as u64) {
        log::crash(format_args!(
            "the monitor has {} MiB left behind its page tables, too little for {cpus} vCPUs: it needs more memory, or the machine fewer of them",
            rest / (1 << 20)
        ));
    }
    better::begin(rest);
    let shares = Shares::of(rest, cpus as u64);
    let second = shares::second_entries(user.tables.len().into());
    MACHINE.set(Machine {
        codes: Shared::new(
            Cache::new_for(user, kernel, cpus, LOOKUP_ENTRIES, patience::WAITS)
                .backed(second)
                .taking(shares.notes as usize)
                .marking((0..cpus as u32).map(vcpus::marks).collect()),
        ),
        kept: store::open(&plan, shares, begins),
        homes: cache::Homes::of(&plan.map),
        plan,
    });
    suspend::make();
    // The self-tests count the interrupts that they get, and to give back a piece that was joined takes some. With `better` they have that too: two
    // that held too much were found by it.
    #[cfg(feature = "checks")]
    if !start::is_selftest() || cfg!(feature = "better") {
        apart::crumble();
    }
    system::count_from(saved.map_or(0, |saved| saved.counter()));
    match saved {
        Some(saved) => suspend::resume(&saved),
        None => {
            let context = start::boot().arm_x0;
            #[cfg(all(feature = "selftest", feature = "checks"))]
            let context = crate::plant::without(context);
            system::power()[0].set(Switch::Ordered {
                entry: start::boot().arm_entry,
                context,
            });
        }
    }
    // All at once: nobody runs ARM code while another's switch isn't what it is to be.
    MADE.store(true, SeqCst);
    (0..cpus).for_each(system::wake);
}

/// What the vCPUs share of the code they may run.
fn shared() -> &'static Shared {
    &MACHINE.get().codes
}

/// See [`Shared::has_kernels_own`].
#[cfg(feature = "counts")]
pub(crate) fn has_kernels_own() -> bool {
    shared().has_kernels_own()
}

pub(crate) fn cache() -> &'static Cache {
    &shared().cache
}

/// `None`: it isn't made yet, or never is, as in a self-test.
pub(crate) fn cache_if_there() -> Option<&'static Cache> {
    MACHINE.try_get().map(|machine| &machine.codes.cache)
}

/// What this run comes to, for the next one with its translation file.
pub(crate) fn note_ends(room: &cache::RoomLeft) {
    if let Some(machine) = MACHINE.try_get() {
        store::note_ends(machine.kept, room);
    }
}

/// Where the machine's units have the ARM registers.
pub(crate) fn plan() -> &'static Plan {
    &MACHINE.get().plan
}

/// The same, packed.
fn homes() -> &'static cache::Homes {
    &MACHINE.get().homes
}

/// A translator for the machine's register plan.
pub(crate) fn translator() -> Translator {
    Translator::new(MACHINE.get().plan.clone())
}

/// Runs ARM code on this vCPU from the state in `vcpu`, until it stops.
pub(crate) fn run(host: &mut Monitor, vcpu: &mut Vcpu, translator: &mut impl Translate) -> Stopped {
    let (number, machine) = (host.here.number, MACHINE.get());
    // A self-test on its own says itself which ways it takes.
    if !host.is_alone() {
        percpu::me().way.take_short(true);
        hot::begin();
    }
    let mut runtime = Runtime::new(&machine.codes.cache, code::get(), &machine.plan, number);
    if !host.is_alone() {
        runtime = runtime.keeping(machine.kept);
    }
    #[cfg(feature = "counts")]
    let translator = &mut counts::Timed(translator);
    let translator = &mut idle::Hurried(translator);
    #[cfg(feature = "checks")]
    let translator = &mut crate::checks::again::Twice(translator);
    runtime.run(vcpu, host, translator)
}

/// Nobody waits for vCPU `number` as it does this, and it goes into no translated code and uses nothing that it has of the cache.
fn away<T>(number: usize, does: impl FnOnce() -> T) -> T {
    cache().away(number);
    let done = does();
    cache().quiet(number);
    done
}

/// Whether vCPU `number` has a kick that it hasn't had, for [`Monitor::await_kick`].
pub(crate) fn is_kicked(number: usize) -> bool {
    KICKS[number].is_there()
}

/// The same for a vCPU that hasn't begun.
pub(crate) fn set_kicked(number: usize, is_kicked: bool) {
    KICKS[number].set(is_kicked);
}

/// Runs the ARM system on this vCPU, once its switch says so: from where the orders say, or from where it was when the machine was saved.
/// [`make`] has set the first one's.
pub(crate) fn boot(number: u32) -> ! {
    let power = &system::power()[number as usize];
    // This is not `Monitor::sleep`, as it began before anything was made.
    let orders = patience::rest(
        || {
            match power.get() {
                _ if !MADE.load(SeqCst) => {}
                Switch::Off => system::attend_while_off(),
                Switch::On => return Ok(None),
                Switch::Ordered { .. } => return Ok(power.orders()),
            }
            park(number, Parked::Off);
            Err(0)
        },
        || false,
    );
    // It has attended to nothing, and the VMM may have wished that it parks as the orders came.
    percpu::me().way.note();
    // SAFETY: this vCPU's own, and the only reference to it: the first one has let go of it before it set the switch.
    let vcpu = unsafe { &mut *vcpus::vcpu(number, El::El1) };
    let mut host = Monitor::new();
    if let Some((pc, x0)) = orders {
        host.system.start(vcpu, pc, x0);
    } else {
        // Should it need a wide machine, which a monitor's state doesn't say, it is behind nothing: it goes on at its own place.
        let pc = vcpu.cpu.pc;
        vcpu.cpu.pc = pc.wrapping_sub(4);
        host.follow(vcpu);
        vcpu.cpu.pc = pc;
        // It may have been set, and a `wfe` more is no matter.
        host.events = EVENTS.load(Relaxed).wrapping_sub(1);
    }
    host.system.attend_to_all(vcpu);
    let pc = vcpu.cpu.pc;
    if let Next::Goto(pc) = host.system.go_on(vcpu, pc, Next::Resume) {
        vcpu.cpu.pc = pc;
    }
    let stopped = run(&mut host, vcpu, &mut translator());
    log::crash(format_args!("the ARM system stopped: {stopped:x?}"))
}

/// Shows the VMM this vCPU's registers and stops, if the VMM asks for that, until it has seen them.
/// Nobody waits for this vCPU meanwhile: the caller has let go of the page tables and the code cache.
fn park(number: u32, how: Parked<'_>) {
    // Once more if the VMM has asked again meanwhile. Its interrupt for that may have come before the call was over.
    while let Some(park) = system::park() {
        let vcpu = match how {
            Parked::At(vcpu, pc) => Some((vcpu, pc)),
            Parked::Off | Parked::Anew { .. } => None,
        };
        // SAFETY: this vCPU's own, before the call.
        unsafe { vcpus::show(number, park, vcpu) };
        suspend::stopped(number, park, how);
        hearing::stopped(|| apart::away(|| x86::call_vmm(abi::Call::Parked)));
    }
}

/// The same for the monitor's own one, which has none.
pub(crate) fn park_own(park: u32) {
    // SAFETY: this vCPU's own, before the call, and `make` made room for it.
    unsafe { vcpus::show(start::boot().cpus, park, None) };
    apart::away(|| x86::call_vmm(abi::Call::Parked));
}

/// One vCPU's side of [`Host`].
pub(crate) struct Monitor {
    here: Here,
    shadow: Shadow,
    /// How ARM addresses are translated now.
    regime: Regime,
    /// Whose code it may run.
    codes: Codes,
    /// The last access that the ARM system was told it may not do, until that comes again.
    aborted: Option<Aborted>,
    faulted: Box<Faulted>,
    /// Those that faulted last, each at a place that its address gives it.
    known: Box<[Option<Known>]>,
    reached: Box<[Option<Reached>]>,
    stops: Box<[Option<Stop>]>,
    system: System,
    /// The last of [`abi::Shared::plain_changes`] that this vCPU knows of.
    pub(crate) plain_changes: u64,
    /// How many of [`EVENTS`] this vCPU knows of. Another number: its event register is set.
    events: u32,
    row: Row,
    /// The last moment that [`Monitor::go_in`] has come back for.
    told: Moment,
    #[cfg(feature = "checks")]
    checks: crate::checks::Checks,
    /// There is no ARM kernel: an exception ends [`run`], and any interrupt ends a `wfi`.
    #[cfg(feature = "selftest")]
    pub(crate) alone: bool,
}

/// It is made on the stack that a vCPU starts on, and handed on by value.
const _: () = assert!(size_of::<Monitor>() <= 2048);

/// What a vCPU does that sleeps in an instruction, once it is awake.
#[derive(Clone, Copy)]
enum After {
    /// It goes on behind the instruction.
    Next,
    /// It starts anew.
    Start { entry: u64, context: u64 },
}

/// The `wfe`s that came one right after the other: the loop of somebody who waits.
#[derive(Clone, Copy, Default)]
struct Row {
    count: u32,
    /// When the last one ended.
    ended: u64,
}

/// What is seldom asked for, apart from the rest for its room.
#[derive(Default)]
struct Faulted {
    tried: Tried,
    /// The access that was given up just now, as a debugger wants to hear of it: whoever did it by hand asks at once what to do instead.
    watched: Option<Watched>,
}

/// An access that a watchpoint is for.
#[derive(Clone, Copy)]
struct Watched {
    /// The address that ARM tells.
    far: u64,
    write: bool,
}

/// An access that raised a data abort.
#[derive(Clone, Copy)]
struct Aborted {
    pc: u64,
    va: u64,
    access: Access,
    user: bool,
}

/// What there is to know of an instruction that faulted.
#[derive(Clone, Copy)]
pub(crate) struct Known {
    /// The host address where a vCPU left its code.
    rip: u64,
    /// Where it goes on once the fault is mended.
    pub(crate) mended: u64,
    /// The unit, and the instruction's word as the unit counts them.
    unit: UnitId,
    word: u32,
    /// The way back to it.
    pub(crate) place: Option<cache::Middle>,
    pub(crate) homes: Homes,
    pub(crate) inst: Inst,
    /// Whether that is the unit's, and not one that was [read again](cache::is_read_again), which has to explain each fault.
    pub(crate) is_units: bool,
}

/// Where an exception stopped the vCPU in the middle of a unit, and what it takes to go on there. The `ERET` comes soon, mostly.
#[derive(Clone, Copy)]
struct Stop {
    pc: u64,
    ctx: Ctx,
    place: cache::Middle,
    homes: Homes,
}

/// How many are kept, each at a place that its address gives it: of a program and a kernel at least, and of some programs
/// that sleep in the kernel.
const STOPS: usize = 32;

/// How many are kept, in two lines each.
const KNOWN: usize = 256;
/// So many have one place.
const WAYS: usize = 2;

/// A plain load or store that has reached a device, for the vector that does it.
#[derive(Clone, Copy)]
pub(crate) struct Site {
    pub(crate) plain: Plain,
    /// The registers of its address, the one that it stores, and the one that it loads, behind it.
    pub(crate) base: Slot,
    pub(crate) index: Slot,
    pub(crate) from: Slot,
    pub(crate) to: Slot,
    /// The host address behind it.
    pub(crate) behind: u64,
}

/// An access that has reached a device.
#[derive(Clone, Copy)]
#[repr(align(64))]
struct Reached {
    /// As in [`Known`].
    rip: u64,
    unit: UnitId,
    /// `None`: it is no plain one, or more would change than its own register.
    site: Option<Site>,
}
const _: () = assert!(size_of::<Reached>() <= 128);

/// How many of them are kept, each at a place that its address gives it.
const REACHED: usize = 64;

/// Where the vector finds an ARM register.
#[derive(Clone, Copy)]
pub(crate) enum Slot {
    /// In the host's of this number.
    Host(u8),
    /// In [`Cpu`](state::Cpu).
    X(u8),
    Sp,
    /// It is ZR.
    Zero,
}

impl Reached {
    /// # Safety
    /// That of [`Cache::origin`].
    #[cold]
    unsafe fn find(rip: u64, read: impl FnOnce(&Origin) -> Option<u32>) -> Option<Reached> {
        // SAFETY: the caller's word.
        let mut origin = unsafe { cache().origin(rip) }?;
        if origin.instruction.is_none() {
            origin.instruction = read(&origin);
        }
        Some(Reached {
            rip,
            unit: origin.unit,
            // SAFETY: the same.
            site: unsafe { Site::of(&origin, rip) },
        })
    }
}

impl Site {
    /// # Safety
    /// `origin` is what [`Cache::origin`] says of `rip`, and that of it.
    unsafe fn of(origin: &Origin, rip: u64) -> Option<Site> {
        // Of one that has been begun there may be more to do.
        if origin.mended(rip) != origin.start {
            return None;
        }
        let plain = Plain::of(&a64::decode(origin.instruction?))?;
        // SAFETY: as above.
        let behind = unsafe { cache().behind(origin) }?;
        let changed = (!plain.writes()).then_some(plain.rt.0);
        let aside = Aside::of(origin, &behind, changed, homes())?;
        let home = |register: Reg, host: fn(&Aside, u8) -> Option<u8>| match register {
            Reg::ZR => Slot::Zero,
            Reg(n) => match (host(&aside, n), register) {
                (Some(host), _) => Slot::Host(host),
                (None, Reg::SP) => Slot::Sp,
                (None, _) => Slot::X(n),
            },
        };
        Some(Site {
            plain,
            base: home(plain.base, Aside::from),
            index: home(plain.index, Aside::from),
            from: home(plain.rt, Aside::from),
            to: home(plain.rt, Aside::to),
            behind: aside.host,
        })
    }
}

/// The registers that say how addresses are translated, as an ARM CPU starts: the MMU is off.
pub(crate) fn reset() -> Registers {
    Registers {
        pa_bits: system::own_identity().told_bits(),
        wide: start::boot().is_wide(),
        ..Registers::default()
    }
}

/// The address space that a regime's tables are for.
fn key(regime: &Regime) -> Key {
    let (asid, table) = codes::program(regime);
    Key { asid, table }
}

/// What must not change under the mappings that a vCPU keeps. For a table's address, ARM asks for a new
/// ASID or a TLBI.
fn common(regime: &Regime) -> Regime {
    let of = |half: Option<Half>| half.map(|half| Half { table: 0, ..half });
    Regime {
        asid: 0,
        low: of(regime.low),
        high: of(regime.high),
        ..*regime
    }
}

/// Whether all that a vCPU has mapped by one regime means the same by another.
pub(crate) fn keeps_mappings(before: &Regime, after: &Regime) -> bool {
    common(before) == common(after)
}

impl Monitor {
    /// This vCPU's, with the ARM MMU off. There is one for each vCPU, for good, as its page tables
    /// are.
    pub(crate) fn new() -> Monitor {
        let number = percpu::me().number;
        let regime = Regime::new(&reset()).unwrap_or_else(refused);
        let mut monitor = Monitor {
            here: Here {
                number: number as usize,
            },
            shadow: tables::shadow(number as usize),
            regime,
            codes: Codes::new(number as usize),
            aborted: None,
            faulted: Box::default(),
            known: vec![None; KNOWN].into(),
            reached: vec![None; REACHED].into(),
            stops: vec![None; STOPS].into(),
            system: System::new(number as usize),
            plain_changes: log::shared().plain_changes.load(Acquire),
            events: EVENTS.load(Relaxed),
            row: Row::default(),
            told: Moment::default(),
            #[cfg(feature = "checks")]
            checks: crate::checks::Checks::new(),
            #[cfg(feature = "selftest")]
            alone: false,
        };
        monitor.shadow.sleep(&monitor.here);
        monitor.enter_space();
        monitor
    }

    /// The registers that say how addresses are translated are others now.
    pub(crate) fn translate(&mut self, vcpu: &mut Vcpu, registers: &Registers) {
        // Seldom does it: for tables of an address space that has none.
        patience::may_wait();
        let regime = match Regime::new(registers) {
            Ok(regime) => regime,
            Err(_) if may_widen(registers) => self.widen(vcpu),
            Err(why) => refused(why),
        };
        let before = replace(&mut self.regime, regime);
        if !keeps_mappings(&before, &regime) {
            self.shadow.drop_all(&self.here);
        }
        self.enter_space();
        let ready = &mut vcpu.private.ready[El::El0 as usize];
        // EL1 leaves the code it is in after each write of such a register, and one that is only noted leads to no other code.
        self.codes.follow(shared(), (&before, &self.regime), ready);
    }

    /// The machine goes on in a new monitor, as a wide one, from behind this instruction. Here it ends.
    fn widen(&mut self, vcpu: &mut Vcpu) -> ! {
        log::log!(
            "monitor: this kernel uses 48 bits of address: the machine goes on as a wide one"
        );
        ask_for_wider();
        // As one that sleeps, it does what others ask of it, and parks.
        match self.sleep(vcpu, After::Next, (None, 0), |_, _| None::<Infallible>) {}
    }

    fn enter_space(&mut self) {
        if let Err(failed) = self
            .shadow
            .enter(&self.here, &self.regime, key(&self.regime))
        {
            log::crash(format_args!("no page tables: {failed:?}"));
        }
    }

    /// Whether an access of the instruction at `pc` has EL0's rights: as a program's, or as one
    /// of EL1's such as LDTR.
    fn as_user(&mut self, vcpu: &Vcpu) -> bool {
        if El::of(vcpu.private.ctx) == El::El0 {
            return true;
        }
        let access = self.instruction(vcpu).and_then(|inst| inst.access());
        access.is_some_and(|access| access.user)
    }

    /// What the vCPU is at. `None`: it has gone meanwhile.
    fn instruction(&mut self, vcpu: &Vcpu) -> Option<Inst> {
        let found = fetched(
            &mut self.shadow,
            (&self.here, &self.regime),
            vcpu,
            vcpu.cpu.pc,
        );
        found.map(|(_, word)| a64::decode(word))
    }

    /// The vCPU's.
    pub(crate) const fn number(&self) -> usize {
        self.here.number
    }

    pub(crate) const fn is_alone(&self) -> bool {
        #[cfg(feature = "selftest")]
        return self.alone;
        #[cfg(not(feature = "selftest"))]
        return false;
    }

    /// The instruction at `pc` ends in an exception.
    fn raise(&self, vcpu: &mut Vcpu, trap: Trap) -> Next {
        if self.is_alone() {
            if !matches!(trap, Trap::Svc(_)) {
                log::log!("{trap:x?} at {:#x}", vcpu.cpu.pc);
            }
            return Next::Leave;
        }
        if let Trap::Fetch(_) = trap {
            system::tell_of_vector(vcpu);
        }
        Next::Goto(el1::raise(vcpu, trap))
    }

    /// What the code at `rip` was made from, where a vCPU has left it for a fault, and the ARM address: most faults come from
    /// few places. `None`: no unit's code is there, or one that accesses nothing, or that has registers where no unit meets another.
    ///
    /// # Safety
    /// That of [`Cache::origin`].
    pub(crate) unsafe fn known(&mut self, vcpu: &Vcpu, rip: u64) -> Option<(&Known, u64)> {
        let set = (rip ^ rip >> 7 ^ rip >> 14) as usize % (KNOWN / WAYS) * WAYS;
        let set = &mut self.known[set..set + WAYS];
        let at = set
            .iter()
            .position(|known| known.as_ref().is_some_and(|known| known.rip == rip));
        if let Some(at) = at {
            // The one used last is the first.
            set[..=at].rotate_right(1);
        } else {
            set.rotate_right(1);
            if let Some(old) = set[0].take() {
                regret::thrown(
                    Bound::Faults,
                    regret::hash(&[self.here.number as u64, old.rip]),
                );
            }
        }
        // SAFETY: the caller's word.
        let still = |known: &Known| unsafe { cache().still(known.unit, known.word) };
        let pc = if let Some(known) = &set[0]
            && let Some((_, pc)) = still(known)
        {
            pc
        } else {
            let since = regret::now();
            // SAFETY: as above.
            let origin = unsafe { cache().origin(rip) }?;
            let is_units = origin.instruction.is_some();
            let read = || word_of(&mut self.shadow, (&self.here, &self.regime), vcpu, &origin);
            let word = origin.instruction.or_else(read)?;
            set[0] = Some(Known {
                rip,
                mended: origin.mended(rip),
                unit: origin.unit,
                word: origin.row.word,
                // SAFETY: the caller's word: the vCPU was there just now.
                place: unsafe { cache().left_at(&origin) },
                homes: Homes::of(&origin, homes())?,
                inst: a64::decode(word),
                is_units,
            });
            let name = regret::hash(&[self.here.number as u64, rip]);
            regret::needed(Bound::Faults, name).took(since);
            origin.pc
        };
        Some((set[0].as_ref()?, pc))
    }

    /// The plain load or store at `rip`, where a vCPU has left it for a fault. `None`: it is something else, or more would change
    /// than its own register.
    ///
    /// # Safety
    /// That of [`Cache::origin`].
    pub(crate) unsafe fn site(&mut self, vcpu: &Vcpu, rip: u64) -> Option<&Site> {
        let at = (rip ^ rip >> 6 ^ rip >> 12) as usize % REACHED;
        let still = |it: &Reached| it.rip == rip && cache().is_still(it.unit);
        if !self.reached[at].as_ref().is_some_and(still) {
            let since = regret::now();
            let name = |rip| regret::hash(&[self.here.number as u64, rip]);
            // SAFETY: the caller's word.
            let new = unsafe {
                Reached::find(rip, |origin| {
                    word_of(&mut self.shadow, (&self.here, &self.regime), vcpu, origin)
                })
            }?;
            let old = self.reached[at].replace(new);
            if let Some(old) = old.filter(|old| old.rip != rip) {
                regret::thrown(Bound::Reached, name(old.rip));
            }
            regret::needed(Bound::Reached, name(rip)).took(since);
        }
        self.reached[at].as_ref()?.site.as_ref()
    }

    /// Whether [`Monitor::device`] may know the page at `va`.
    pub(crate) fn has_device(&self, va: u64) -> bool {
        self.shadow.has_device(va)
    }

    /// Reads or, with a `value`, writes `bytes` of a device at `va`, a multiple of them, for the level that the vCPU is at: in
    /// short, on a page that has been found out about before. `None`: nothing has been done.
    pub(crate) fn device(
        &mut self,
        vcpu: &Vcpu,
        va: u64,
        bytes: usize,
        value: Option<u64>,
    ) -> Option<u64> {
        let user = El::of(vcpu.private.ctx) == El::El0;
        let asked = (value.is_some(), user, pan(&self.regime, vcpu));
        // It may take the VMM long to answer, and no other vCPU is to wait for this one meanwhile: neither for its units, nor, once
        // `shadow` knows the page, for the access.
        self.shadow.sleep(&self.here);
        let regime = &self.regime;
        let done = self.shadow.by_hand_with(&self.here, |shadow, here| {
            let leaf = shadow.device(here, regime, va, asked)?;
            let pa = leaf.at(va);
            // The RAM needs more than this if it is written. A write to the interrupt controller may have an interrupt come at
            // once.
            if guest::ram(pa).is_some() || system::has(pa) {
                cold_path();
                return None;
            }
            counts::about(What::ByHand(Target::new(pa, leaf.allows.memory)));
            match aes::quick(pa, bytes, value) {
                Quick::Here(value) => Some(value),
                Quick::Vmms => Some(guest::device(pa, bytes, value)),
                Quick::Long => None,
            }
        });
        self.shadow.wake(&self.here);
        done
    }

    /// Where the ARM CPU's registers are at the start of that row. `None`: some are elsewhere than any unit has them that meets another.
    pub(crate) fn homes_at(origin: &Origin) -> Option<Homes> {
        Homes::of(origin, homes())
    }

    /// Remembers where an exception that is about to be taken stops the vCPU, whose state is that at the row's start.
    pub(crate) fn stops_at(&mut self, vcpu: &Vcpu, place: Option<cache::Middle>, homes: Homes) {
        let pc = vcpu.cpu.pc;
        let new = place.map(|place| Stop {
            pc,
            ctx: ctx(vcpu),
            place,
            homes,
        });
        let old = replace(&mut self.stops[stop_of(pc)], new);
        if let Some(old) = old.filter(|old| (old.pc, old.ctx) != (pc, ctx(vcpu))) {
            regret::thrown(Bound::Stops, self.stop_name(old.pc, old.ctx));
        }
    }

    fn stop_name(&self, pc: u64, ctx: Ctx) -> u64 {
        regret::hash(&[self.here.number as u64, pc, ctx.0.into()])
    }

    /// Whether an `ERET` to `pc` leads to such a place, and the vCPU can go there as it is.
    pub(crate) fn stopped_at(&self, vcpu: &Vcpu, pc: u64) -> bool {
        let stop = self.stop(vcpu, pc);
        if regret::ON && stop.is_none() {
            regret::needed(Bound::Stops, self.stop_name(pc, ctx(vcpu))).cost(0);
        }
        stop.is_some_and(|stop| {
            let vectors = || percpu::me().way.vectors();
            // SAFETY: the vCPU is between two units, and goes there now or not at all.
            stop.homes.may_go_on(&vcpu.cpu, homes(), vectors)
                && (!start::boot().is_wide() || runtime::have_been_asked(&vcpu.cpu, false))
                && unsafe { cache().again(self.here.number, &stop.place) }
        })
    }

    fn stop(&self, vcpu: &Vcpu, pc: u64) -> Option<&Stop> {
        let stop = self.stops[stop_of(pc)].as_ref();
        stop.filter(|stop| (stop.pc, stop.ctx) == (pc, ctx(vcpu)))
    }

    /// Has `gpr` say what the code there expects. The host address, and EFLAGS. `None`: [`Monitor::stopped_at`] would say no.
    pub(crate) fn to_stop(&self, vcpu: &mut Vcpu, gpr: &mut [u64; 16]) -> Option<(u64, u64)> {
        let stop = self.stop(vcpu, vcpu.cpu.pc)?;
        Some((stop.place.start, stop.homes.give(&mut vcpu.cpu, gpr)))
    }

    /// What an interrupt that came in translated code is about, but for what needs the vCPU out of it. `None`: that is it. Otherwise
    /// whether the ARM system may have an interrupt to take now.
    pub(crate) fn attend(&mut self, vcpu: &mut Vcpu) -> Option<bool> {
        let asked = percpu::me().marks.get() >> (apic::REQUEST - 0xe0) & 1 != 0;
        // The next access of the unit may be to that memory.
        let moved = log::shared().plain_changes.load(Acquire) != self.plain_changes;
        if asked || moved || system::park().is_some() || self.is_alone() {
            return None;
        }
        // What a unit has asked in an earlier row and still goes by, as where the address in a base register lies.
        #[cfg(feature = "checks")]
        let relied_on = |vcpu: &Vcpu| (vcpu.private.low_end, vcpu.private.ctx, vcpu.private.pan);
        #[cfg(feature = "checks")]
        let before = relied_on(vcpu);
        self.system.attend(vcpu);
        #[cfg(feature = "checks")]
        assert_eq!(relied_on(vcpu), before, "attended under a unit");
        Some(el1::due(vcpu))
    }

    /// Has the vCPU take that interrupt, at the state that it has. The address where it goes on. `None`: there is none after all.
    pub(crate) fn interrupt(&self, vcpu: &mut Vcpu) -> Option<u64> {
        match self.system.go_on(vcpu, vcpu.cpu.pc, Next::Resume) {
            Next::Goto(pc) => Some(pc),
            Next::Resume | Next::Leave => None,
        }
    }

    /// [`Host::data_fault`] of an instruction, for whoever may have it at hand, and maybe what [`Monitor::fill`] has just
    /// said of the access.
    pub(crate) fn refused(
        &mut self,
        vcpu: &mut Vcpu,
        inst: impl Fn() -> Inst,
        va: u64,
        write: bool,
        first: Option<(runtime::Access, Failed)>,
    ) -> AfterFault {
        let at = self.regime.untag(va, false);
        let done = || inst().access();
        let access = if write { Access::Write } else { Access::Read };
        // As a program's access, or as one of EL1's such as LDTR.
        let el0 = El::of(vcpu.private.ctx) == El::El0;
        let user = el0 || done().is_some_and(|access| access.user);
        let pan = pan(&self.regime, vcpu);
        let same =
            |(first, _): &(runtime::Access, _)| (first.va, first.write, user) == (at, write, el0);
        let filled = match first.filter(same) {
            Some((_, failed)) => Err(failed),
            None => self
                .shadow
                .fill(&self.here, &self.regime, at, access, user, pan),
        };
        // An access that would fault does so first.
        if filled.is_ok()
            && vcpu.private.ctx.has(Ctx::POINTS)
            && let Some(watched) = self.faulted.watched.take()
        {
            let Watched { far, write } = watched;
            return self.raise(vcpu, Trap::Watchpoint { va: far, write }).into();
        }
        match filled {
            // Also for an address with a tag, which a unit may have taken out. If it has not, the runtime
            // does the access by hand.
            Ok(Filled::Mapped) => Next::Resume.into(),
            Ok(Filled::ByHand(leaf)) => {
                counts::about(What::ByHand(Target::new(leaf.at(at), leaf.allows.memory)));
                AfterFault::ByHand
            }
            Err(Failed::Arm(fault)) => {
                let done = done();
                if done.is_some_and(|access| access.bytes == 0) {
                    // A DC, which asks for less than a load and has a syndrome of its own.
                    return match self.maintained(vcpu, va) {
                        Ok(_) => AfterFault::ByHand,
                        Err(next) => next.into(),
                    };
                }
                // An atomic that could not even read fails as a load.
                let (write, fault) = match done {
                    Some(access) if write && access.load => {
                        let regime = &self.regime;
                        let read = self.shadow.look(&self.here, |here| {
                            walk(*here, regime, vcpu, at, Access::Read, user)
                        });
                        read.map_or_else(|fault| (false, fault), |_| (true, fault))
                    }
                    _ => (write, fault),
                };
                counts::about(What::DataAbort);
                self.faulted.tried.gets_on();
                if at == va {
                    let pc = vcpu.cpu.pc;
                    self.aborted = Some(Aborted {
                        pc,
                        va,
                        access,
                        user,
                    });
                }
                self.raise(vcpu, Trap::Data { va, write, fault }).into()
            }
            Err(failed) => log::crash(format_args!(
                "no page for an access to {va:#x} at {:#x}: {failed:?}",
                vcpu.cpu.pc
            )),
        }
    }

    /// The ARM system goes on at `pc`. If that is where an access was refused, it has most likely mapped
    /// the page meanwhile: this maps it here too, which spares the access a second fault.
    #[inline(always)]
    fn try_again(&mut self, vcpu: &mut Vcpu, pc: u64) {
        if let Some(aborted) = self.aborted.take_if(|aborted| aborted.pc == pc) {
            self.map_again(vcpu, aborted);
        }
    }

    #[inline(never)]
    fn map_again(&mut self, vcpu: &mut Vcpu, aborted: Aborted) {
        let Aborted {
            va, access, user, ..
        } = aborted;
        let pan = pan(&self.regime, vcpu);
        let filled = self
            .shadow
            .fill(&self.here, &self.regime, va, access, user, pan);
        // If nothing can be mapped, the access finds out itself.
        let (Ok(_) | Err(_)) = filled;
        self.tell_units(vcpu);
    }

    /// The parts of a wide machine's addresses belong to others than units know, after so many `changes`.
    #[cold]
    #[inline(never)]
    fn tell_of_parts(&self, vcpu: &mut Vcpu, changes: u64) {
        vcpu.private.parts_change = changes;
        vcpu.private.moved = layout().moved();
        if let Some(va) = self.shadow.is_on_programs() {
            is_on_programs(va);
        }
        for (index, part) in vcpu.private.parts.iter_mut().enumerate() {
            let [users, kernels] = self.shadow.parts_of(index);
            *part = if users { 0 } else { Private::NOT_USERS }
                | if kernels { 0 } else { Private::NOT_KERNELS };
        }
    }

    /// Tells units what they may do by themselves with the page tables as they are.
    pub(crate) fn tell_units(&self, vcpu: &mut Vcpu) {
        vcpu.private.low_end = self.shadow.low_end();
        let changes = self.shadow.parts_changed();
        if vcpu.private.parts_change != changes {
            self.tell_of_parts(vcpu, changes);
        }
        // EL1 with PAN set reaches nothing that is for this space alone, neither data nor code.
        let may_switch =
            self.regime.on && self.shadow.keeps_from_el1() && !self.codes.has_spaces_own();
        vcpu.private.may_switch = may_switch.into();
    }

    /// Maps the page at `va` that an access of translated code found missing, if the level it runs at may do that there.
    /// Finding out which instruction it was takes longer than this, and only what is refused needs it. `LDTR` and its like
    /// count as EL1's own here: where units do those, a page that EL0 may not touch is not mapped.
    pub(crate) fn fill(&mut self, vcpu: &mut Vcpu, va: u64, write: bool) -> Result<bool, Failed> {
        let access = if write { Access::Write } else { Access::Read };
        // In a wide machine only `LDTR` and its like have the CPU look for an address of the low half in EL1.
        let is_users = start::boot().is_wide() && va >> 63 == 0;
        let user = El::of(vcpu.private.ctx) == El::El0 || is_users;
        let pan = pan(&self.regime, vcpu);
        let filled = self
            .shadow
            .fill(&self.here, &self.regime, va, access, user, pan);
        let mapped = filled? == Filled::Mapped;
        if mapped {
            self.tell_units(vcpu);
        }
        Ok(mapped)
    }

    /// The vCPU goes back to the access of `va` at `rip`, or looks for another way to do it. If that goes on for ever, the log says where, and a monitor with checks ends the machine.
    ///
    /// # Safety
    /// That of [`Cache::origin`].
    pub(crate) unsafe fn tries(
        &mut self,
        vcpu: &Vcpu,
        (rip, va): (u64, u64),
        registers: impl FnOnce() -> [u64; 16],
    ) {
        if !self.faulted.tried.again((rip, va), registers) {
            return;
        }
        cold_path();
        // SAFETY: the caller's word.
        let Some(origin) = (unsafe { cache().origin(rip) }) else {
            return;
        };
        let (pc, frame) = (origin.pc, origin.key.frame);
        let now = fetched(&mut self.shadow, (&self.here, &self.regime), vcpu, pc);
        let now = now.map(|(frame, _)| frame);
        let by = self.here.number;
        let what = format_args!(
            "cpu {by} does not get beyond {pc:#x} ({rip:#x}), whose access to {va:#x} faults again and again. The code is of the page {frame:#x}, and a fetch finds {now:x?}"
        );
        // A test is to fail there and then, not to run into its time limit, which says nothing.
        if cfg!(feature = "checks") {
            log::crash(what);
        }
        system::once(Said::Stands(pc), what);
    }

    /// The ARM address that code of a level meant by one of x86's. `open`: EL1 may reach the pages of programs.
    pub(crate) fn arm_address(&self, at: u64, el: El, open: bool) -> u64 {
        if !start::boot().is_wide() {
            return at;
        }
        // The tests of a stretch keep each kind of access to its own parts.
        let is_users = el == El::El0 || open && !self.shadow.is_kernels(at);
        layout().to_arm(at, is_users)
    }

    /// Whether there is something to catch up with.
    pub(crate) fn is_behind(&self, vcpu: &Vcpu) -> bool {
        vcpu.private.switched != 0
    }

    /// Comes first when a unit has been left, before anybody asks for anything: all that follows is for the page tables
    /// that the registers name, which a unit may have written.
    #[inline(always)]
    pub(crate) fn catch_up(&mut self, vcpu: &mut Vcpu) {
        if self.is_behind(vcpu) {
            self.follow_units(vcpu);
        }
    }

    /// A unit has written the registers that name the page tables.
    #[inline(never)]
    fn follow_units(&mut self, vcpu: &mut Vcpu) {
        vcpu.private.switched = 0;
        counts::part(What::Switch, || self.follow(vcpu));
        self.tell_units(vcpu);
    }

    /// What is read, if it is done. `None`: nothing has changed.
    pub(crate) fn quick(&mut self, vcpu: &mut Vcpu, register: u16, value: u64) -> Option<u64> {
        self.system.quick(vcpu, a64::SysReg(register), value)
    }

    /// `ERET`, to a state that this CPU has. The address where that leads is a vector's if it lets an interrupt in.
    pub(crate) fn go_back(&mut self, vcpu: &mut Vcpu) -> u64 {
        let to = el1::eret(vcpu, |_, _| Ok(()));
        self.try_again(vcpu, to);
        match self.system.go_on(vcpu, to, Next::Goto(to)) {
            Next::Goto(to) => to,
            Next::Resume | Next::Leave => to,
        }
    }

    /// The same for an operation that no table of ours has.
    fn unknown(&self, vcpu: &mut Vcpu, word: u32) -> Next {
        let (el, pc) = (El::of(vcpu.private.ctx), vcpu.cpu.pc);
        let inst = a64::decode(word);
        system::once(
            Said::Word(word),
            format_args!("{inst:?} is not known, in {el:?} at {pc:#x}"),
        );
        self.raise(vcpu, Trap::Undefined(word))
    }

    /// From here on others wait for this vCPU where it may use what they drop. It has let go of what they dropped before,
    /// or [`way::enter`] is to come back at once, for the runtime to do that.
    fn go_in(&mut self) {
        #[cfg(feature = "selftest")]
        assert!(
            !cache().is_away(self.here.number),
            "into code, whose memory may be used again meanwhile"
        );
        cache().go_in(self.here.number);
        self.shadow.wake(&self.here);
        while alone::is_anothers(self.here.number) {
            self.shadow.sleep(&self.here);
            cache().come_out(self.here.number);
            alone::wait(self.here.number);
            cache().go_in(self.here.number);
            self.shadow.wake(&self.here);
        }
        // Once for each change: the rest of an instruction is done in the unit it began in.
        if let Some(moment) = cache().missed(self.here.number)
            && self.told != moment
        {
            self.told = moment;
            percpu::me().way.note();
        }
    }

    /// Compares what the vCPU may enter with ARM's tables.
    #[cfg(feature = "checks")]
    fn check(&mut self, vcpu: &Vcpu, frame: &Frame) {
        let Some(began) = self.checks.begin() else {
            return;
        };
        let mut around = Waits {
            shadow: &mut self.shadow,
            here: &self.here,
        };
        let who = (self.here.number, &self.codes, shared());
        let rsp = frame.gpr[usize::from(state::host::RETURNS)];
        let at = (vcpu.private.ctx.with(vcpu.cpu.float_ctx()), frame.rip, rsp);
        self.checks.look(who, &self.regime, &mut around, at);
        self.make_again(vcpu, frame.rip);
        self.checks.end(began);
    }

    /// Makes a unit again that is there, and compares.
    #[cfg(feature = "checks")]
    fn make_again(&mut self, vcpu: &Vcpu, rip: u64) {
        use crate::checks::again;

        /// Reads by the tables of now.
        struct Reads<'a> {
            host: &'a mut Monitor,
            vcpu: &'a Vcpu,
            va_page: u64,
        }

        impl runtime::Peek for Reads<'_> {
            fn read(&mut self, at: i64, to: &mut [u8]) -> bool {
                let va = self.va_page.wrapping_add_signed(at);
                self.host.peek(self.vcpu, va, to)
            }

            fn pointer(&mut self, at: i64) -> Option<i64> {
                let mut pointer = [0; 8];
                let read = self.read(at, &mut pointer);
                read.then(|| (u64::from_le_bytes(pointer).wrapping_sub(self.va_page)).cast_signed())
            }
        }

        if !crate::checks::has_room() {
            again::went_without();
            return;
        }
        let Some((key, image)) = self.checks.next(shared(), rip) else {
            return;
        };
        let mut words = vec::Vec::new();
        let words = guest::words(&key, &mut words);
        // A region has a path too, which nobody has kept.
        if !image.is_of(words) || image.is_region() {
            return;
        }
        let number = self.here.number;
        if !image.is_read() {
            self.checks.came(number, &key, &[again::own(&image)]);
            return;
        }
        let Some(unit) = image.unit() else {
            again::went_without();
            return;
        };
        let (mut known, mut tagged) = (unit::Words::NONE, vec::Vec::new());
        let digest = cache::store::PageDigest::of(words);
        MACHINE.get().kept.known(digest, key.ctx, &mut known);
        cache().known(&key, &mut known);
        cache().tagged(key.frame, &mut tagged);
        let profile = MACHINE.get().kept.profile(digest, key.ctx);
        let notes = profile.and_then(|profile| unit::notes::Notes::decode(profile.bytes(), words));
        let mut splits = unit::Words::NONE;
        cache().splits(key.frame, &mut splits);
        let ways = notes.map(|notes| (notes.all_ways(words), splits));
        let mut reads = Reads {
            host: self,
            vcpu,
            va_page: key.va_page,
        };
        let hints = (&known, &tagged[..], ways.as_ref());
        match again::make(
            &unit,
            (words, key.ctx),
            hints,
            (&mut translator(), &mut reads),
        ) {
            Some(came) => self.checks.came(number, &key, &came),
            None => again::went_without(),
        }
    }

    /// Gives up all it has mapped if the memory that devices have is elsewhere now. The VMM has sent an interrupt for that, so
    /// this comes before the next ARM instruction.
    fn follow_devices(&mut self) {
        let changes = log::shared().plain_changes.load(Acquire);
        if replace(&mut self.plain_changes, changes) != changes {
            self.shadow.drop_all(&self.here);
            self.enter_space();
        }
    }

    /// Stops for the VMM, if it asks for that.
    fn park_if_asked(&mut self, vcpu: &Vcpu) {
        if system::park().is_some() {
            let number = self.here.number;
            away(number, || {
                park(number as u32, Parked::At(vcpu, vcpu.cpu.pc));
            });
        }
    }

    /// After another vCPU's request: if that waits and does not run, this one lets it.
    fn make_way(&mut self) {
        if patience::is_waited_for() {
            away(self.here.number, patience::nap_until_waiters_run);
        }
    }

    /// Sleeps until `found` has something: it is asked now, and after every interrupt. An ARM interrupt may be due then.
    /// With a `limit`, a value of the time-stamp counter, it is asked then too, and may leave an ARM interrupt waiting.
    /// Before it sleeps it watches for as many cycles as `least` says, or more.
    /// `after` is what the vCPU does behind it, in a machine that is saved meanwhile and goes on in another monitor, which begins with the end of the sleep.
    fn sleep<T>(
        &mut self,
        vcpu: &mut Vcpu,
        after: After,
        (limit, least): (Option<u64>, u64),
        found: impl Fn(&System, &mut Vcpu) -> Option<T>,
    ) -> T {
        let number = self.here.number;
        let mut rest = hearing::Rest::default();
        let look = || {
            rest.ends(|| self.system.waits());
            self.system.attend(vcpu);
            if let Some(found) = found(&self.system, vcpu) {
                return Ok(found);
            }
            let is_on = !self.is_alone() && system::power()[number].is_on();
            park(
                number as u32,
                match after {
                    After::Next if is_on => Parked::At(vcpu, vcpu.cpu.pc.wrapping_add(4)),
                    After::Start { entry, context } if is_on => Parked::Anew { entry, context },
                    _ => Parked::Off,
                },
            );
            #[cfg(feature = "counts")]
            if is_on {
                self.system.check(vcpu, limit.is_some());
            }
            let due = self.system.deadline(vcpu);
            let due = limit.map_or(due, |limit| if due == 0 { limit } else { limit.min(due) });
            rest.begins(due);
            Err(due)
        };
        // Whoever wants a dropped unit's memory need not wait for a sleeper.
        let found = away(number, || {
            patience::rest_behind(least, look, || {
                cache().make_room_ahead() || store::rest(MACHINE.get().kept)
            })
        });
        // To sleep it may have put the timer off.
        self.system.tell_units(vcpu);
        if system::park().is_some() {
            percpu::me().way.note();
        }
        self.follow_devices();
        found
    }

    /// `wfe`: waits for a `sev`, or for a store to where the vCPU's last load-exclusive was, which is how
    /// kernels wait for a lock. ARM lets it end at any time, so it does after a microsecond: only then does
    /// an interrupt come through.
    ///
    /// Where some vCPU has no CPU, the lock may be that one's, or the next turn at it, and what counts is to give a CPU up.
    /// macOS's kernel sleeps [until it is kicked](Monitor::await_kick), but only after 100 of these. So the first ones
    /// of a row end at once, and whoever goes on after them, as he has no such sleep, naps.
    fn wait_for_event(&mut self, vcpu: &Vcpu) {
        const TRIES: u32 = 128;
        // More than a turn of such a loop takes.
        let short = start::boot().tsc_hz / 200_000;
        let goes_on = x86::rdtsc() - self.row.ended < short;
        self.row.count = if goes_on { self.row.count + 1 } else { 0 };
        if self.row.count >= TRIES || !patience::lacks_a_cpu() {
            self.watch_for_event(vcpu);
        }
        self.row.ended = x86::rdtsc();
    }

    #[expect(clippy::disallowed_methods, reason = "for a microsecond")]
    fn watch_for_event(&mut self, vcpu: &Vcpu) {
        let first = vcpu.cpu.excl_val[0] as u8;
        let mut watched = None;
        if let Some(address) = vcpu.cpu.exclusive_address(start::boot().is_wide()) {
            // How many bytes it read is not known. A lock's lowest one changes with every owner.
            let _ = self.parts(vcpu, address, 1, Access::Read, |piece, _, _| {
                if let Piece::Ram(at) = piece {
                    watched = Some(Piece::Ram(at));
                }
            });
        }
        // A microsecond.
        let until = x86::rdtsc() + start::boot().tsc_hz / 1_000_000;
        loop {
            let events = EVENTS.load(Relaxed);
            if events != self.events {
                self.events = events;
                return;
            }
            if watched.is_some_and(|piece| piece.load(1) as u8 != first) {
                return;
            }
            if x86::rdtsc() >= until {
                return patience::nap_for_unknown();
            }
            core::hint::spin_loop();
        }
    }

    fn sleep_until_interrupted(&mut self, vcpu: &mut Vcpu, after: After) {
        #[cfg(feature = "selftest")]
        if self.is_alone() {
            crate::selftest::sharing::a_sleep_begins();
            // Nobody keeps an interrupt for this vCPU, as the ARM system does. So one that came since the last sleep ends this one at once:
            // whoever sends a single one can't see whether it is there before the sleep is.
            let heard = &crate::selftest::HEARD[self.here.number];
            let before = heard.load(Relaxed);
            let now = self.sleep(vcpu, after, (None, 0), |_, _| {
                let now = percpu::taken_all();
                (now != before).then_some(now)
            });
            heard.store(now, Relaxed);
            return;
        }
        self.sleep(vcpu, after, (None, 0), |system, vcpu| {
            system.wakes(vcpu).then_some(())
        });
    }

    /// The kernel has spun for a while for a lock whose holder, or another waiter before this one, may have no CPU. Now
    /// this vCPU sleeps until it is kicked.
    ///
    /// macOS waits with its interrupts masked, so one that comes is nothing for it to do. Ending the sleep for that had the kernel
    /// begin anew with its `wfe`s, and as the timer's stays, no later sleep was one: a third of all that a login on a full host waited in `wfe`.
    /// So the sleep goes on, as Apple's hypervisor has it. There it has no end but the kick, here it has one, whatever the kernel does.
    ///
    /// Not where the host has CPUs enough: there a waiter that looks again and again has the lock 3 us after it was let go, and one that is woken 10.
    ///
    /// Only together with [`patience::run_next`], which has the host run who was kicked: one that sleeps on and then waits for a CPU holds up all behind
    /// it. In one login beside 26 busy threads on 20 CPUs, 280 short programs took 10.6 to 16.4 s with this alone and 8 vCPUs, 10.6 to 11.0 with both,
    /// and 10.5 to 12.1 with neither; with 14 vCPUs 36 to 52 s with this alone and 7 to 9 with both.
    ///
    /// Where nobody tells who has no CPU, it goes by how [late](Late) kicks are, and watches first while they are.
    fn await_kick(&mut self, vcpu: &mut Vcpu) {
        let number = self.here.number;
        let (kick, second) = (&KICKS[number], start::boot().tsc_hz);
        // Tests have it always, as their host may never be full.
        let is_full = cfg!(any(feature = "checks", feature = "selftest")) || patience::is_crowded();
        let limit =
            (is_full && el1::masks_all(vcpu)).then(|| x86::rdtsc() + start::boot().tsc_hz / 200);
        let measures = patience::measures_kicks();
        if kick.begins() {
            let least = if measures {
                LATE.watch(x86::rdtsc(), second)
            } else {
                0
            };
            let slept = hearing::slept(number);
            patience::woken(|| {
                self.sleep(vcpu, After::Next, (limit, least), |system, vcpu| {
                    // Asked in any case: it also tells the ARM system of a timer that is due, which then sets no deadline any more.
                    let wakes = system.wakes(vcpu);
                    let ends = limit.map_or(wakes, |limit| x86::rdtsc() >= limit);
                    (kick.is_there() || ends).then_some(())
                });
            });
            let has_slept = hearing::slept(number) != slept;
            let kicked = kick.ends();
            if measures {
                if has_slept && least != 0 {
                    LATE.is_shorter(second);
                }
                if let Some(at) = kicked {
                    let now = x86::rdtsc();
                    let late = now.saturating_sub(at);
                    HANDED[usize::from(has_slept)].note(late);
                    if has_slept {
                        LATE.woke(late, now, second);
                    }
                }
            }
        } else {
            kick.ends();
        }
        // The next `wfe`s are the first ones of a row again.
        self.row = Row::default();
    }

    /// Drops mappings, `all` vCPUs' or this one's, and the code that was reached by them.
    fn unmap(&mut self, vcpu: &mut Vcpu, op: Op, all: bool) {
        #[cfg(feature = "checks")]
        let number = cache().tlbi();
        counts::part(What::Unmap, || {
            if all {
                self.shadow.invalidate(&self.here, op);
            } else {
                self.shadow.invalidate_here(&self.here, &self.regime, op);
            }
        });
        #[cfg(all(feature = "selftest", feature = "checks"))]
        if all {
            crate::plant::tlbi(number, op);
        }
        counts::part(What::Uncache, || {
            let ready = &mut vcpu.private.ready[El::El0 as usize];
            let mut around = Waits {
                shadow: &mut self.shadow,
                here: &self.here,
            };
            self.codes
                .unmap(shared(), &self.regime, &mut around, (op, all), ready);
        });
        #[cfg(feature = "checks")]
        crate::checks::unmapped(number, op, (!all).then_some(self.here.number));
    }

    /// A `TLBI` by address for all vCPUs that a unit of EL1 has come to, if the unit may go on behind it as if nothing had been: no code
    /// is at these addresses, this unit's included. Whether it is done. To do it once more does no harm.
    ///
    /// If the `TLBI` names any part of a mapping, all of it goes, so a page of code beside the named one may lose its own: in a block, or in a
    /// run of contiguous entries. Whoever finds code by a mapping larger than a page says so for the 32 MiB around it, or for all addresses, before it goes
    /// there, and then [`Cache::has_none_at`] is false for any address in them while there is some code in them. So it speaks for all of the mapping,
    /// not for the named page alone. The unit's own memory stays as it is while this vCPU is in units, and its page has a count until the
    /// vCPU has left it, also if others have dropped it.
    pub(crate) fn unmap_at_once(&mut self, vcpu: &mut Vcpu, op: SysOp, value: u64) -> bool {
        /// No interrupt is taken meanwhile.
        const LONGEST: u64 = 1 << 21;
        let op = mmu::tlbi(op.crm(), op.op2(), value, &self.regime);
        let Some((op @ Op::Range { va, len, .. }, true)) = op else {
            return false;
        };
        if len > LONGEST || !cache().has_none_at(&(va..=va.saturating_add(len - 1))) {
            return false;
        }
        let had = self.unfinished();
        #[cfg(feature = "checks")]
        let number = cache().tlbi();
        counts::part(What::Unmap, || self.shadow.invalidate(&self.here, op));
        #[cfg(feature = "checks")]
        crate::checks::unmapped(number, op, None);
        self.settle(vcpu, had);
        true
    }

    /// Behind maintenance, for the `dsb` to come. `had`: whether it had something to wait for before.
    fn settle(&mut self, vcpu: &mut Vcpu, had: bool) {
        // Of many in a row, the second one is a sign that the DSB has to wait anyway.
        let unfinished = self.unfinished() && (had || !self.finish_alone(vcpu));
        vcpu.shown.unfinished = unfinished.into();
    }

    /// The vCPU's registers that say how addresses are translated have changed.
    fn follow(&mut self, vcpu: &mut Vcpu) {
        let registers = system::paging(vcpu);
        counts::tables(registers.ttbr0);
        self.translate(vcpu, &registers);
        vcpu.private.recalled = Private::NO_PAGE;
        if self.codes.has_named() {
            // On a short way the vector registers are the ARM program's, and what was named is compared by the CPU's SHA-256, which uses
            // them (`image::sha256`).
            x86::keep_vectors(|| self.codes.work_off(shared(), copy));
        }
    }

    /// Whether EL0 has named lines that nobody has worked off yet.
    #[cfg(feature = "selftest")]
    pub(crate) const fn has_named(&self) -> bool {
        self.codes.has_named()
    }

    /// Calls `each` with every aligned piece of `len` bytes from `va` on: where it is, how far that is from `va`, and its length of 1, 2, 4 or 8 bytes. An access of such a size to a multiple
    /// of it is one piece, and so done at once, but for a device, whose pieces have `widest` bytes at most. The error is the first address that the access cannot
    /// reach; then nothing was called.
    fn pieces(
        &mut self,
        vcpu: &Vcpu,
        va: u64,
        len: usize,
        access: Access,
        widest: usize,
        mut each: impl FnMut(Piece, usize, usize),
    ) -> Result<(), u64> {
        self.parts(vcpu, va, len, access, |start, from, to| {
            let mut done = from;
            while done < to {
                let piece = start.on(done - from);
                let size = piece.reach(to - done, widest);
                each(piece, done, size);
                done += size;
            }
        })
    }

    /// Reads guest memory by pieces.
    fn load(&mut self, vcpu: &Vcpu, va: u64, to: &mut [u8], widest: usize) -> Result<(), u64> {
        self.pieces(
            vcpu,
            va,
            to.len(),
            Access::Read,
            widest,
            |piece, at, len| {
                to[at..][..len].copy_from_slice(&piece.load(len).to_le_bytes()[..len]);
            },
        )
    }

    /// Writes it, likewise.
    fn store(&mut self, vcpu: &Vcpu, va: u64, from: &[u8], widest: usize) -> Result<(), u64> {
        self.pieces(
            vcpu,
            va,
            from.len(),
            Access::Write,
            widest,
            |piece, at, len| {
                let mut value = [0; 16];
                value[..len].copy_from_slice(&from[at..][..len]);
                piece.store(len, u128::from_le_bytes(value));
            },
        )?;
        if aes::has_job() {
            // It takes a while, and no other vCPU is to wait for this one meanwhile.
            self.shadow.sleep(&self.here);
            aes::finish();
            self.shadow.wake(&self.here);
        }
        Ok(())
    }

    /// Calls `each` for the part of `len` bytes from `va` on that is on one x86 page, and for the one on
    /// the next: where it starts, and how far from `va` that is and its end. The error as above.
    fn parts(
        &mut self,
        vcpu: &Vcpu,
        va: u64,
        len: usize,
        access: Access,
        mut each: impl FnMut(Piece, usize, usize),
    ) -> Result<(), u64> {
        assert!(len as u64 <= PAGE, "{len} bytes in one access");
        let first = len.min((PAGE - va % PAGE) as usize);
        let user = self.as_user(vcpu);
        let watched = if vcpu.private.ctx.has(Ctx::POINTS) {
            self.meets(vcpu, (va, len), access)
        } else {
            None
        };
        let mut is_told = false;
        if self.regime.untag(va, false) != va {
            system::count_tagged(vcpu.cpu.pc);
        }
        // Bit 55 says which half it is, as the ones above may be a tag.
        if user && El::of(vcpu.private.ctx) == El::El1 && va >> 55 & 1 == 0 {
            // From the next one on, units do it.
            self.shadow.close(&self.here);
        }
        let (regime, number) = (&self.regime, self.here.number);
        loop {
            let done = self.shadow.by_hand_with(&self.here, |shadow, here| {
                if access == Access::Write && alone::is_anothers(number) {
                    return None;
                }
                let mut find = |va: u64| {
                    let at = regime.untag(va, false);
                    // By this others needn't wait for a device. But then it has to be all that is accessed.
                    let asked = (access == Access::Write, user, pan(regime, vcpu));
                    let known = (first == len)
                        .then(|| shadow.device(here, regime, at, asked).copied())
                        .flatten();
                    let leaf =
                        known.map_or_else(|| walk(*here, regime, vcpu, at, access, user), Ok);
                    let pa = leaf.map_err(|_| va)?.at(at);
                    if access == Access::Write {
                        shadow.writes(here, pa);
                    }
                    Ok::<_, u64>(Piece::at(pa))
                };
                let parts = [(0, first), (first, len)];
                let mut found = [None; 2];
                for (found, (from, to)) in found.iter_mut().zip(parts) {
                    if from < to {
                        match find(va.wrapping_add(from as u64)) {
                            Ok(start) => *found = Some(start),
                            Err(va) => return Some(Err(va)),
                        }
                    }
                }
                if watched.is_some() {
                    is_told = true;
                    return Some(Err(va));
                }
                for (start, (from, to)) in found.into_iter().flatten().zip(parts) {
                    each(start, from, to);
                }
                Some(Ok(()))
            });
            match done {
                Some(done) => {
                    if is_told {
                        self.faulted.watched = watched;
                    }
                    return done;
                }
                None => alone::wait(number),
            }
        }
    }

    /// Whether a debugger wants to hear of an access. [`Monitor::refused`] tells it.
    #[cold]
    #[inline(never)]
    fn meets(&mut self, vcpu: &Vcpu, (va, len): (u64, usize), access: Access) -> Option<Watched> {
        let at = self.regime.untag(va, false);
        // An atomic is one write here, and a load too, which counts first.
        let write = access == Access::Write;
        let inst = if write { self.instruction(vcpu) } else { None };
        let done = inst.and_then(|inst| inst.access());
        let kinds = match write {
            true if done.is_some_and(|done| done.load) => &[false, true][..],
            true => &[true],
            false => &[false],
        };
        kinds.iter().find_map(|&write| {
            let by = el1::watched(vcpu, at, len as u64, write)?;
            Some(Watched {
                far: va.wrapping_add(by),
                write,
            })
        })
    }

    /// Whether a DSB has something to wait for.
    fn unfinished(&self) -> bool {
        self.codes.unfinished() || self.shadow.unfinished()
    }

    /// What the DSB behind a TLBI does, if there is nobody to wait for, so that it needn't come here. Whether that
    /// is done. An IC leaves the DSB more to do.
    fn finish_alone(&mut self, vcpu: &Vcpu) -> bool {
        vcpu.private.recalled == Private::NO_PAGE
            && self.codes.finish_alone(shared())
            && self.shadow.finish_alone(&self.here)
    }

    /// The machine is about to stop; until it does, this vCPU must do nothing more.
    fn end(&mut self, call: abi::Call) -> ! {
        cache().away(self.here.number);
        note_ends(&cache().room());
        store::finish(MACHINE.get().kept);
        noted::tell();
        better::tell_all();
        hearing::tell_all();
        stands::tell();
        #[cfg(feature = "selftest")]
        {
            let gone = cache_tally();
            let (notes, code) = (gone.gone_for_notes, gone.gone_for_code);
            let all = notes + code;
            log::log!(
                "monitor: room: {all} units went for want of it, {code} of them for the code of others"
            );
            let [_, least, _] = heap::stands().map(|frames| frames * PAGE);
            let work = store::work();
            log::log!("monitor: heap: {least} bytes were left at the least, of {work} for work");
            percpu::stacks();
        }
        x86::call_vmm(call);
        x86::halt()
    }

    /// Goes on at `pc` as a vCPU that was just switched on.
    fn start(&mut self, vcpu: &mut Vcpu, pc: u64, x0: u64) -> Next {
        self.system.start(vcpu, pc, x0);
        self.follow(vcpu);
        Next::Goto(pc)
    }

    /// Maintenance of a TLB or a cache, and `AT`. What it leaves for a DSB is in `queued` and `shadow`.
    fn maintenance(&mut self, vcpu: &mut Vcpu, word: u32, value: u64) -> Next {
        /// `IC`, `DC` and `AT`.
        const IC: u16 = 7;
        const TLBI: u16 = 8;
        const TLBI_NXS: u16 = 9;
        if !el1::allows(vcpu, word) {
            return self.raise(vcpu, Trap::Undefined(word));
        }
        let op = SysOp((word >> 5) as u16 & 0x3fff);
        counts::about(What::Maintain(op.0));
        if let Some((access, user, pan)) = el1::at(vcpu, op) {
            let regime = &self.regime;
            let at = regime.untag(value, false);
            let found = self.shadow.look(&self.here, |here| {
                let leaf = mmu::walk(here, regime, at, user)?;
                // Without the MMU nothing is EL0's.
                leaf.check(access, user, pan && regime.on).map(|()| leaf)
            });
            el1::set_par(vcpu, at, found);
            return Next::Resume;
        }
        match (op.op1(), op.crn(), op.crm(), op.op2()) {
            // IC IVAU
            (3, IC, 5, 1) => {
                let pa = match self.maintained(vcpu, value) {
                    Ok(pa) => pa,
                    Err(next) => return next,
                };
                if El::of(vcpu.private.ctx) == El::El0 {
                    #[cfg(feature = "checks")]
                    self.checks.names(pa);
                    self.codes.name(shared(), pa, copy);
                    return Next::Resume;
                }
                #[cfg(feature = "checks")]
                let began = cache().now();
                #[cfg(all(feature = "selftest", feature = "checks"))]
                crate::plant::ic(crate::said::Place::page(pa), began);
                // Pages of either size may have been copied from there.
                for size in [PAGE, cache::PAGE] {
                    let frame = cache::frame(pa, size as usize / 4);
                    self.codes.queue(cache().drop_frame(frame));
                }
                #[cfg(feature = "checks")]
                crate::checks::dropped(crate::said::Place::page(pa), began);
                vcpu.private.recalled = value & !(PAGE - 1);
            }
            // IC IALLUIS, IC IALLU
            (0, IC, 1 | 5, 0) => {
                let read = |key: &cache::Key, first, words: &mut [u32]| copy(key.at(first), words);
                #[cfg(feature = "checks")]
                let began = cache().now();
                #[cfg(all(feature = "selftest", feature = "checks"))]
                crate::plant::ic(crate::said::Place::All, began);
                self.codes.queue(cache().drop_changed(read));
                #[cfg(feature = "checks")]
                crate::checks::dropped(crate::said::Place::All, began);
            }
            // DC by address, and by set and way: data and instructions are coherent, as they are on the
            // host.
            (0, IC, 6, 1) | (3, IC, 10..=14, 1) => {
                if let Err(next) = self.maintained(vcpu, value) {
                    return next;
                }
            }
            (0, IC, 6 | 10 | 14, 2) => {}
            (0, TLBI | TLBI_NXS, crm, op2) => {
                let Some((op, all)) = mmu::tlbi(crm, op2, value, &self.regime) else {
                    return self.unknown(vcpu, word);
                };
                self.unmap(vcpu, op, all);
            }
            _ => return self.unknown(vcpu, word),
        }
        Next::Resume
    }

    fn hvc(&mut self, vcpu: &mut Vcpu, immediate: u16) -> Next {
        let (power, behind) = (system::power(), vcpu.cpu.pc.wrapping_add(4));
        match psci::hvc(vcpu, immediate, system::numbering(), power) {
            Call::Done => {}
            Call::Goto(pc) => return Next::Goto(pc),
            Call::Wake(cpu) => system::wake(cpu),
            Call::Suspend => {
                self.sleep_until_interrupted(vcpu, After::Next);
                return self.system.go_on(vcpu, behind, Next::Resume);
            }
            Call::Off => {
                let own = &power[self.here.number];
                own.set_off();
                let (pc, x0) = self.sleep(vcpu, After::Next, (None, 0), |_, _| own.orders());
                return self.start(vcpu, pc, x0);
            }
            Call::SystemSuspend { entry, context } => {
                self.sleep_until_interrupted(vcpu, After::Start { entry, context });
                return self.start(vcpu, entry, context);
            }
            Call::AwaitKick => {
                counts::about(What::AwaitKick);
                self.await_kick(vcpu);
                return self.system.go_on(vcpu, behind, Next::Resume);
            }
            Call::Kick(cpu) => {
                let now = if patience::measures_kicks() {
                    x86::rdtsc()
                } else {
                    0
                };
                if KICKS[cpu].kick(now) {
                    system::wake(cpu);
                    patience::run_next(cpu);
                }
            }
            Call::NoCpu(cpu) => system::once(
                Said::NoCpu(cpu),
                format_args!(
                    "the ARM system starts a CPU that it calls {cpu:#x}, and there is none: this machine has {}, and the last one is {:#x}",
                    power.len(),
                    system::numbering().affinity(power.len() - 1)
                ),
            ),
            Call::NotOffered(function) => system::once(
                Said::Call(function),
                format_args!(
                    "a hypervisor's function {function:#x} is asked for, which is not offered"
                ),
            ),
            Call::Unknown(function) => system::once(
                Said::Call(function),
                format_args!("hvc with function {function:#x}, which there is none of"),
            ),
            Call::SystemOff => {
                counts::tell();
                self.end(abi::Call::Off)
            }
            Call::SystemReset => {
                log::log!(
                    "monitor: the ARM system resets the machine, {} ms after its start",
                    hearing::since_start()
                );
                self.end(abi::Call::Reset)
            }
        }
        Next::Resume
    }

    /// Where the memory at `va` is, for the maintenance of a cache, which needs the right to read it. PAN has no
    /// say in that.
    fn maintained(&mut self, vcpu: &mut Vcpu, va: u64) -> Result<u64, Next> {
        let user = El::of(vcpu.private.ctx) == El::El0;
        let regime = &self.regime;
        let found = self.shadow.look(&self.here, |here| {
            let at = regime.untag(va, false);
            let leaf = mmu::walk(here, regime, at, user)?;
            leaf.check(Access::Read, user, false)?;
            Ok(leaf.at(at))
        });
        found.map_err(|fault| self.raise(vcpu, Trap::Maintenance { va, fault }))
    }
}

impl Monitor {
    /// Whether there is an instruction at `pc`, or else the fault's status.
    fn fetchable(&mut self, vcpu: &Vcpu, pc: u64) -> Result<(), u8> {
        let user = El::of(vcpu.private.ctx) == El::El0;
        let regime = &self.regime;
        let at = regime.untag(pc, true);
        self.shadow.look(&self.here, |here| {
            let leaf = walk(*here, regime, vcpu, at, Access::Fetch, user);
            let leaf = leaf.map_err(mmu::Fault::status)?;
            word(leaf.at(at)).map(drop).ok_or(NO_MEMORY.0 as u8)
        })
    }
}

/// A vCPU's own page tables, as [`Codes`] has to do with them.
struct Waits<'a> {
    shadow: &'a mut Shadow,
    here: &'a Here,
}

impl Around for Waits<'_> {
    type Tables = Here;

    fn look<T>(&mut self, read: impl FnMut(&Here) -> T) -> T {
        self.shadow.look(self.here, read)
    }

    fn pause_for(&mut self, cpu: usize) {
        patience::pause_for(|other| other as usize == cpu);
    }

    fn is_held(&self, cpu: usize, turns: u32) -> bool {
        let is_held = patience::is_held(cpu, turns);
        #[cfg(feature = "selftest")]
        patience::LEFT.fetch_add(is_held.into(), Relaxed);
        is_held
    }
}

impl Host for Monitor {
    #[inline(always)]
    unsafe fn enter(&mut self, vcpu: &mut Vcpu, frame: &mut Frame) -> Left {
        patience::done();
        apart::pass();
        let open = !start::boot().is_wide() && !pan(&self.regime, vcpu);
        self.tell_units(vcpu);
        let own: *mut Monitor = self;
        percpu::me().way.serve(Some(own));
        counts::enter();
        #[cfg(feature = "selftest")]
        if !self.is_alone() {
            self.system.check_told(vcpu);
        }
        #[cfg(feature = "checks")]
        self.check(vcpu, frame);
        self.go_in();
        let from = frame.rip;
        // SAFETY: the caller's word, and `run` was given this vCPU's own state.
        let left = unsafe { way::enter(vcpu, frame, open) };
        #[cfg(feature = "checks")]
        // SAFETY: the vCPU was in translated code just now, and has not been `quiet` since.
        unsafe {
            better::found(&left, frame.rip);
        }
        // All loads and stores of ARM's are done.
        self.shadow.sleep(&self.here);
        cache().come_out(self.here.number);
        if let Left::Interrupted = left
            && !self.is_alone()
        {
            // An interrupt that finds the vCPU where it came in has waited since before that, and says nothing of this code.
            let rip = Some(frame.rip).filter(|&rip| rip != from);
            // SAFETY: the vCPU was in that code just now, and has not been `quiet` since.
            unsafe { hot::interrupted(rip, frame.gpr[usize::from(state::host::RETURNS)]) };
        }
        counts::left(El::of(vcpu.private.ctx) == El::El1, &left);
        counts::looked_up(vcpu, &left);
        self.catch_up(vcpu);
        left
    }

    fn empty_returns(&self, el1: bool) -> u64 {
        vcpus::empty(self.here.number as u32, if el1 { El::El1 } else { El::El0 })
    }

    fn space(&mut self, vcpu: &Vcpu) -> SpaceId {
        let is_exact = El::of(vcpu.private.ctx) == El::El0;
        self.codes.space(shared(), &self.regime, is_exact)
    }

    fn code_page(&mut self, vcpu: &Vcpu, va: u64) -> Result<CodePage, Fault> {
        #[cfg(feature = "checks")]
        percpu::check_room();
        let el0 = El::of(vcpu.private.ctx) == El::El0;
        let regime = &self.regime;
        let at = regime.untag(va, true);
        let mut around = Waits {
            shadow: &mut self.shadow,
            here: &self.here,
        };
        let may_run = |leaf: &Leaf| check(leaf, regime, vcpu, Access::Fetch, el0);
        let codes = &mut self.codes;
        let page = counts::part(What::CodePage, || {
            codes.page(regime, &mut around, (at, el0), may_run)
        });
        page.map_err(|fault| Fault(fault.status().into()))
    }

    fn look(&mut self, pages: &mut [Asked]) {
        let mut around = Waits {
            shadow: &mut self.shadow,
            here: &self.here,
        };
        self.codes.look(shared(), &self.regime, &mut around, pages);
    }

    fn compare(&mut self, looks: &mut [Look]) {
        let mut around = Waits {
            shadow: &mut self.shadow,
            here: &self.here,
        };
        self.codes
            .compare(shared(), &self.regime, &mut around, looks);
    }

    fn copy_code(
        &mut self,
        _: &Vcpu,
        page: &CodePage,
        to: &mut [u32; PAGE_WORDS],
    ) -> Result<(), Fault> {
        counts::part(What::CopyCode, || {
            let to = &mut to[..page.words];
            let ends = [page.frame, page.frame + size_of_val(to) as u64 - 4].map(guest::ram);
            let [Some(from), Some(_)] = ends else {
                return Err(NO_MEMORY);
            };
            // SAFETY: the RAM is mapped for good, `to` is as long, and a page and words are aligned. Others may
            // write there meanwhile, and ARM lets a CPU run some instructions as they were or as they
            // become, never as a mixture: so whole words.
            unsafe { x86::copy_words(from.cast(), to.as_mut_ptr(), to.len()) };
            Ok(())
        })
    }

    fn word(&mut self, vcpu: &Vcpu, frame: u64) -> Option<u32> {
        let pc = vcpu.cpu.pc;
        let found = fetched(&mut self.shadow, (&self.here, &self.regime), vcpu, pc);
        found.filter(|its| its.0 == frame).map(|its| its.1)
    }

    fn part<T>(&mut self, part: Part, run: impl FnOnce() -> T) -> T {
        counts::part(What::Of(part), run)
    }

    fn peek(&mut self, vcpu: &Vcpu, va: u64, to: &mut [u8]) -> bool {
        let el0 = El::of(vcpu.private.ctx) == El::El0;
        let regime = &self.regime;
        self.shadow.look(&self.here, |here| {
            let mut done = 0;
            while done < to.len() {
                let at = regime.untag(va.wrapping_add(done as u64), false);
                let Ok(leaf) = walk(*here, regime, vcpu, at, Access::Read, el0) else {
                    return false;
                };
                let len = (to.len() - done).min((PAGE - at % PAGE) as usize);
                for (at, to) in (leaf.at(at)..).zip(&mut to[done..][..len]) {
                    let Some(word) = word(at & !3) else {
                        return false;
                    };
                    *to = word.to_le_bytes()[at as usize % 4];
                }
                done += len;
            }
            true
        })
    }

    fn is_shared(&mut self, vcpu: &Vcpu, va: u64) -> bool {
        let el0 = El::of(vcpu.private.ctx) == El::El0;
        let regime = &self.regime;
        let at = regime.untag(va, true);
        let is_shared = self.shadow.look(&self.here, |here| {
            let leaf = walk(*here, regime, vcpu, at, Access::Fetch, el0);
            leaf.is_ok_and(|leaf| leaf.allows.global)
        });
        store::far(is_shared);
        is_shared
    }

    fn target(&self, _: &Vcpu, pc: u64) -> u64 {
        self.regime.untag(pc, true)
    }

    fn exception(&mut self, vcpu: &mut Vcpu, exception: Exception) -> Next {
        let trap = match exception {
            Exception::Hvc(immediate) => {
                counts::about(What::Hvc);
                return self.hvc(vcpu, immediate);
            }
            Exception::Undefined(word) if counts::asked(word) => return Next::Resume,
            Exception::Eret => {
                counts::about(What::Eret);
                self.codes.work_off(shared(), copy);
                let to = el1::eret(vcpu, |vcpu, pc| self.fetchable(vcpu, pc));
                self.try_again(vcpu, to);
                return self.system.go_on(vcpu, to, Next::Goto(to));
            }
            Exception::Svc(immediate) => {
                counts::about(What::Svc);
                Trap::Svc(immediate)
            }
            Exception::Brk(immediate) => Trap::Brk(immediate),
            Exception::Stepped(word) => Trap::Step(word),
            // That there is none to fetch comes first.
            Exception::Breakpoint => match self.fetchable(vcpu, vcpu.cpu.pc) {
                Ok(()) => Trap::Breakpoint,
                Err(status) => Trap::Fetch(status),
            },
            Exception::Undefined(word) => Trap::Undefined(word),
            Exception::FloatTrapped => Trap::FloatTrapped,
            Exception::Fetch(fault) => {
                self.faulted.tried.gets_on();
                Trap::Fetch(fault.0 as u8)
            }
            Exception::Misaligned => Trap::MisalignedPc,
            Exception::Unaligned(runtime::Access { va, write }) => Trap::Unaligned { va, write },
        };
        self.raise(vcpu, trap)
    }

    fn to_step(&mut self, vcpu: &mut Vcpu) -> Option<bool> {
        el1::to_step(vcpu)
    }

    fn has_stepped(&mut self, vcpu: &mut Vcpu) {
        el1::has_stepped(vcpu);
    }

    fn breakpoints(&mut self, vcpu: &Vcpu) -> [Option<u64>; cache::BREAKPOINTS] {
        // One whose page went meanwhile had another exception.
        self.faulted.watched = None;
        let watched = el1::watchpoints(vcpu).into_iter().flatten();
        // Each time, as these may be other tables than the last ones.
        self.shadow
            .keep_apart(&self.here, watched.map(|watchpoint| watchpoint.bytes));
        el1::breakpoints(vcpu)
    }

    fn data_fault(&mut self, vcpu: &mut Vcpu, word: u32, va: u64, write: bool) -> AfterFault {
        self.refused(vcpu, || a64::decode(word), va, write, None)
    }

    fn sys_read(&mut self, vcpu: &mut Vcpu, register: SysReg) -> Option<u64> {
        counts::about(What::Read(register.0));
        self.system.read(vcpu, a64::SysReg(register.0))
    }

    fn sys_write(&mut self, vcpu: &mut Vcpu, register: SysReg, value: u64) -> Option<Next> {
        counts::about(What::Write(register.0));
        let behind = vcpu.cpu.pc.wrapping_add(4);
        let next = match self.system.write(vcpu, a64::SysReg(register.0), value)? {
            Effect::Reenter => {
                // It may be that a debugger wants no more to hear of any. If it does, that is found as EL0 goes on.
                if self.shadow.has_apart() {
                    self.shadow.keep_apart(&self.here, []);
                }
                Next::Goto(behind)
            }
            Effect::Paging => {
                self.follow(vcpu);
                Next::Goto(behind)
            }
            _ => Next::Resume,
        };
        Some(self.system.go_on(vcpu, behind, next))
    }

    fn maintain(&mut self, vcpu: &mut Vcpu, word: u32, value: u64) -> Next {
        let had = self.unfinished();
        let next = self.maintenance(vcpu, word, value);
        self.settle(vcpu, had);
        next
    }

    fn synchronize(&mut self, vcpu: &mut Vcpu, _: u32) -> Next {
        counts::about(What::Dsb);
        self.codes.work_off(shared(), copy);
        #[cfg(feature = "checks")]
        self.checks.has_worked_off();
        let others = self.codes.behind(shared());
        self.shadow.finish(&self.here, others);
        let mut around = Waits {
            shadow: &mut self.shadow,
            here: &self.here,
        };
        self.codes.finish(shared(), &mut around, others);
        vcpu.shown.unfinished = 0;
        vcpu.private.recalled = Private::NO_PAGE;
        Next::Resume
    }

    fn wait(&mut self, vcpu: &mut Vcpu, word: u32) -> Next {
        if !el1::allows(vcpu, word) {
            return self.raise(vcpu, Trap::Undefined(word));
        }
        // The hint's number: CRm:op2.
        const YIELD: u32 = 1;
        const WFE: u32 = 2;
        const WFI: u32 = 3;
        const SEV: u32 = 4;
        const SEVL: u32 = 5;
        match word >> 5 & 0x7f {
            WFI => {
                counts::about(What::Wfi);
                self.codes.work_off(shared(), copy);
                let behind = vcpu.cpu.pc.wrapping_add(4);
                self.sleep_until_interrupted(vcpu, After::Next);
                return self.system.go_on(vcpu, behind, Next::Resume);
            }
            WFE => {
                counts::about(What::Pause);
                self.wait_for_event(vcpu);
            }
            SEV => {
                EVENTS.fetch_add(1, Relaxed);
            }
            SEVL => self.events = EVENTS.load(Relaxed).wrapping_sub(1),
            YIELD => {
                counts::about(What::Pause);
                patience::pause_for_lock();
            }
            _ => {}
        }
        Next::Resume
    }

    fn interrupted(&mut self, vcpu: &mut Vcpu) -> Next {
        let marks = percpu::me().marks.get();
        // A request of another vCPU is for this one to come out of translated code, which it has done.
        if marks >> (apic::REQUEST - 0xe0) & 1 != 0 {
            self.make_way();
        }
        self.system.attend(vcpu);
        if marks >> (apic::TIMER - 0xe0) & 1 != 0 {
            // What a vCPU says as it rests. This one may never do so.
            hearing::say();
            minute::look();
        }
        if !own::is_there() && hot::lends() && !el1::due(vcpu) {
            // As for one that sleeps: nobody has to wait for it. What comes meanwhile is attended to behind it.
            away(self.here.number, || {
                percpu::me().way.take_noted();
                patience::lend();
            });
            if percpu::me().marks.get() >> (apic::REQUEST - 0xe0) & 1 != 0 {
                self.make_way();
            }
            self.system.attend(vcpu);
        }
        self.follow_devices();
        self.park_if_asked(vcpu);
        self.system.go_on(vcpu, vcpu.cpu.pc, Next::Resume)
    }

    fn breathe(&mut self, vcpu: &mut Vcpu) -> Option<Next> {
        x86::interrupts_for_a_moment();
        counts::listens_and_goes_on();
        let is_noted = percpu::me().way.take_noted();
        is_noted.then(|| self.interrupted(vcpu))
    }

    fn is_called(&mut self) -> bool {
        x86::interrupts_for_a_moment();
        counts::listens_and_goes_on();
        percpu::me().way.is_noted()
    }

    fn call_others(&mut self) {
        apic::send_others(apic::REQUEST);
    }
}

impl Memory for Monitor {
    fn read(&mut self, vcpu: &Vcpu, va: u64, to: &mut [u8]) -> Result<(), u64> {
        self.load(vcpu, va, to, 8)
    }

    fn write(&mut self, vcpu: &Vcpu, va: u64, from: &[u8]) -> Result<(), u64> {
        self.store(vcpu, va, from, 8)
    }

    fn read_words(&mut self, vcpu: &Vcpu, va: u64, to: &mut [u8; 8]) -> Result<(), u64> {
        self.load(vcpu, va, to, 4)
    }

    fn write_words(&mut self, vcpu: &Vcpu, va: u64, from: &[u8; 8]) -> Result<(), u64> {
        self.store(vcpu, va, from, 4)
    }

    fn exchange(
        &mut self,
        vcpu: &Vcpu,
        va: u64,
        bytes: usize,
        old: u128,
        new: u128,
    ) -> Result<u128, Undone> {
        let mut found = Err(Undone::Unknown);
        self.parts(vcpu, va, bytes, Access::Write, |piece, _, _| {
            if let Piece::Ram(at) = piece {
                // SAFETY: the RAM is mapped for good, and so are the 16 bytes around these, which are on
                // the same page. It is the ARM system's memory, and no reference of ours is to it. A CPU
                // that runs units has the instruction.
                found = Ok(unsafe { runtime::exchange(at, bytes, old, new) });
            }
        })
        .map_err(|va| Undone::Fault(runtime::Access { va, write: true }))?;
        found
    }

    fn is_kept_alone(&mut self) -> bool {
        let number = self.here.number;
        if start::boot().cpus == 1 || alone::is_kept(number) {
            return true;
        }
        alone::keep_others_out(number, |goes_on| {
            // There is no time to give anybody long to answer.
            patience::is_in_a_hurry();
            self.shadow.wait_until_alone(&self.here, goes_on)
        });
        false
    }

    fn let_others_in(&mut self) {
        alone::done();
    }
}

/// Finds the mapping of `va` for an access with the rights of EL0 (`user`) or EL1.
fn walk(
    here: Here,
    regime: &Regime,
    vcpu: &Vcpu,
    va: u64,
    access: Access,
    user: bool,
) -> Result<Leaf, mmu::Fault> {
    let leaf = mmu::walk(&here, regime, va, user)?;
    check(&leaf, regime, vcpu, access, user)?;
    Ok(leaf)
}

/// Whether a mapping allows an access with the rights of EL0 (`user`) or EL1.
fn check(
    leaf: &Leaf,
    regime: &Regime,
    vcpu: &Vcpu,
    access: Access,
    user: bool,
) -> Result<(), mmu::Fault> {
    leaf.check(access, user, pan(regime, vcpu))
}

/// What the code that the vCPU may run depends on.
pub(crate) fn ctx(vcpu: &Vcpu) -> Ctx {
    vcpu.private.ctx.with(vcpu.cpu.float_ctx())
}

/// Where an address is in [`Monitor::stops`].
const fn stop_of(pc: u64) -> usize {
    (pc >> 2) as usize % STOPS
}

/// Whether PAN keeps EL1 from what EL0 may touch. Without the MMU nothing is EL0's.
fn pan(regime: &Regime, vcpu: &Vcpu) -> bool {
    vcpu.private.pan != 0 && regime.on
}

/// The same by the registers alone: whether AC is 0 in EL1. In a wide machine it is, but where a unit sets it for itself.
pub(crate) fn closed(vcpu: &Vcpu) -> bool {
    start::boot().is_wide()
        || vcpu.private.pan != 0 && vcpu.private.regs[Place::Sctlr as usize] & 1 != 0
}

/// Where a wide machine has the kernel's half.
pub(crate) fn layout() -> Layout {
    if start::boot().wide == abi::WIDE_SECOND {
        Layout::SECOND
    } else {
        Layout::FIRST
    }
}

/// What a wide machine adds to the ARM system's addresses, for accesses with EL0's rights or with EL1's.
pub(crate) fn added(users: bool) -> u64 {
    layout().added(users)
}

/// What a fetch at `pc` would find now: the page, as [`cache::frame`] names it, and the word.
fn fetched(
    shadow: &mut Shadow,
    (here, regime): (&Here, &Regime),
    vcpu: &Vcpu,
    pc: u64,
) -> Option<(u64, u32)> {
    let user = El::of(vcpu.private.ctx) == El::El0;
    shadow.look(here, |here| {
        let leaf = walk(*here, regime, vcpu, pc, Access::Fetch, user).ok()?;
        let at = leaf.at(pc);
        Some((cache::frame(at, codes::words(regime, &leaf)), word(at)?))
    })
}

/// The word of a load or store that its unit doesn't have, if the address still leads to the page that the unit is from, and there is such an
/// instruction.
fn word_of(shadow: &mut Shadow, by: (&Here, &Regime), vcpu: &Vcpu, origin: &Origin) -> Option<u32> {
    let (frame, word) = fetched(shadow, by, vcpu, origin.pc)?;
    (frame == origin.key.frame && cache::is_read_again(word)).then_some(word)
}

/// A word of the ARM system's memory, at a multiple of 4.
fn word(at: u64) -> Option<u32> {
    let from = guest::ram(at)?;
    // SAFETY: that memory is mapped for good. Others may be writing it, so it is read once, as an
    // atomic.
    Some(unsafe { AtomicU32::from_ptr(from.cast()) }.load(Relaxed))
}

/// Copies the words from a physical address on. False if there is no memory.
fn copy(from: u64, to: &mut [u32]) -> bool {
    (from..).step_by(4).zip(to).all(|(at, to)| {
        let word = word(at);
        *to = word.unwrap_or_default();
        word.is_some()
    })
}

/// Has the VMM go on with this machine in a new monitor, as `abi::Call::Wider` says. It returns at once.
#[expect(
    clippy::disallowed_methods,
    reason = "at the start alone, for microseconds"
)]
fn ask_for_wider() {
    // The first vCPU is about to do it, and waits for nobody.
    while !TOLD.load(Acquire) {
        core::hint::spin_loop();
    }
    x86::call_vmm(abi::Call::Wider);
}

/// The kernel has this page where x86's addresses are those that each program needs, which would be slow for good. It isn't so in the second layout,
/// for which the machine is stopped as for being saved, whenever the VMM gets to it. This vCPU goes on until then.
fn is_on_programs(va: u64) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if SAID.swap(true, Relaxed) {
        return;
    }
    if start::boot().wide == abi::WIDE_SECOND {
        log::log!(
            "monitor: the kernel has a page at {va:#x}, where the CPU has what programs need, in either layout: programs are many times slower"
        );
        return;
    }
    log::log!(
        "monitor: the kernel has a page at {va:#x}, where the CPU has what programs need: the machine goes on in the second layout"
    );
    ask_for_wider();
}

/// Whether all that these registers lack is a wide machine, and the VMM can make this one wide.
fn may_widen(registers: &Registers) -> bool {
    let wide = Registers {
        wide: true,
        ..*registers
    };
    start::boot().wide == abi::MAY_WIDEN && Regime::new(&wide).is_ok()
}

/// The ARM system wants page tables that this machine can't have. That is no fault of the monitor's, and the machine ends without a crash.
fn refused(refused: Refused) -> Regime {
    log::log!("monitor: {refused}");
    x86::call_vmm(abi::Call::Refused);
    x86::halt()
}
