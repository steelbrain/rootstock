//! The part of a vCPU that a kernel sees of it, by [`el1`]: what this vCPU's interrupts, its timer and
//! the other vCPUs have to do with that. [`host`](crate::host) calls it, and does what concerns memory
//! and code.
//!
//! An interrupt of the machine only leaves a mark ([`PerCpu::marks`](crate::percpu::PerCpu::marks)), in
//! whatever it interrupts. [`System::attend`] does what the marks ask for, when the vCPU is back in its
//! loop: that is before it runs ARM code again, and before it sleeps.
use alloc::vec::Vec;
use core::fmt::Arguments;
use core::sync::atomic::{
    AtomicI64, AtomicU64,
    Ordering::{Acquire, Relaxed, SeqCst},
};

use a64::SysReg;
use el1::psci::Power;
use el1::{Effect, Identity, Place, Shown, Why, identity, timer};
use gic::{Frame, Gic, Kicks, MAX_CPUS, MAX_SPIS, Numbering, REDISTRIBUTOR_SIZE, Spi};
use runtime::Next;
use state::Vcpu;

use crate::lock::{Lock, Once};
use crate::{aes, apic, counts, log, patience, percpu, rest, start, vcpus, x86};
#[cfg(feature = "counts")]
use crate::{late, quiet};

/// What all vCPUs share.
struct Shared {
    gic: Gic<'static>,
    identity: Identity,
    /// [`vcpus::given`]
    given: Option<&'static AtomicI64>,
}

static SHARED: Once<Shared> = Once::new();
/// `cntvct_mul` and `cntvct_offset`: the counter starts at 0 with the machine, or goes on from where it was saved.
static COUNTER: Once<state::Shown> = Once::new();
static CPUS: [gic::Cpu; MAX_CPUS] = [const { gic::Cpu::new() }; MAX_CPUS];
static SPIS: [Spi; MAX_SPIS] = [const { Spi::new() }; MAX_SPIS];
/// Each waits for its orders at the start, the first one too.
static POWER: [Power; MAX_CPUS] = [const { Power::new(false) }; MAX_CPUS];
const _: () = assert!(abi::MAX_CPUS as usize == MAX_CPUS);

/// How many SPIs there are.
pub(crate) fn spis() -> usize {
    (start::boot().spis as usize).min(MAX_SPIS)
}

/// By which numbers the ARM system knows the vCPUs. `start` has seen that it is one of the two.
pub(crate) fn numbering() -> Numbering {
    match start::boot().cpu_numbers {
        abi::CPUS_IN_A_ROW => Numbering::InARow,
        _ => Numbering::By16,
    }
}

/// Whether the machine is laid out as Apple's virtual ones. macOS stops without their engine for AES, which the program that starts the machine may
/// have itself and not name, and with other numbers for its vCPUs. Nothing else needs either.
fn is_for_macos(boot: &abi::Boot) -> bool {
    boot.engine.at != 0 || numbering() == Numbering::InARow
}

/// What the CPUs say about themselves, in a machine that starts anew.
pub(crate) fn own_identity() -> Identity {
    let boot = start::boot();
    Identity {
        pa_bits: boot.pa_bits,
        wide: boot.is_wide(),
        counter_hz: boot.counter_hz,
        midr: match boot.midr {
            0 => identity::MIDR,
            named => named.into(),
        },
        code_line: 64,
        absent: identity::Absent::of_slow_halves(is_for_macos(boot)),
        numbering: numbering(),
        before: None,
    }
}

/// What the ARM system sees of them.
pub(crate) fn identity() -> &'static Identity {
    &SHARED.get().identity
}

/// Makes the shared part, with CPUs that go on as those that have shown these registers. The first vCPU calls it once.
pub(crate) fn make(before: Option<&'static Shown>) {
    let boot = start::boot();
    if boot.cpus > 16 && numbering() == Numbering::By16 {
        log::log!(
            "monitor: {} vCPUs numbered by 16, as the program that starts the machine wants it: the 17th is 0x100. macOS needs them numbered in a row, and stops as it starts without that",
            boot.cpus
        );
    }
    let gic = Gic::new(&CPUS[..boot.cpus as usize], &SPIS[..spis()])
        .unwrap_or_else(|bad| log::crash(format_args!("{bad}")))
        .numbered(numbering());
    SHARED.set(Shared {
        gic,
        identity: Identity {
            before,
            ..own_identity()
        },
        given: vcpus::given(),
    });
}

/// The virtual counter goes on from this. The first vCPU calls it once, as the last thing that takes any time before the vCPUs go on: what the
/// monitor needs to start is no time that a machine which was suspended is to see.
pub(crate) fn count_from(counter: u64) {
    let boot = start::boot();
    let mut shown = state::Shown {
        cntvct_mul: timer::scale(boot.counter_hz, boot.tsc_hz),
        ..state::Shown::default()
    };
    shown.cntvct_offset = counter.wrapping_sub(timer::count(&shown, x86::rdtsc()));
    COUNTER.set(shown);
    raised(counter);
}

/// The virtual counter when the time-stamp counter is `tsc`.
pub(crate) fn counter(tsc: u64) -> u64 {
    raised(timer::count(COUNTER.get(), tsc))
}

/// `count`, or the last reading that any vCPU was given if that is later: [`state::Plan::apart`]. Where another vCPU is given one in between, it is
/// that, as in translated code.
#[inline(always)]
fn raised(count: u64) -> u64 {
    match SHARED.get().given {
        None => count,
        Some(given) => raise(given, count),
    }
}

#[cold]
fn raise(given: &AtomicI64, count: u64) -> u64 {
    let (count, last) = (count.cast_signed(), given.load(SeqCst));
    if count <= last {
        return last.cast_unsigned();
    }
    let raised = given.compare_exchange(last, count, SeqCst, SeqCst);
    raised.map_or_else(|other| other, |_| count).cast_unsigned()
}

fn show_counter(vcpu: &mut Vcpu) {
    let counter = COUNTER.get();
    vcpu.shown.cntvct_mul = counter.cntvct_mul;
    vcpu.shown.cntvct_offset = counter.cntvct_offset;
}

/// The interrupt controller, for whoever looks at all of it.
pub(crate) fn gic() -> &'static Gic<'static> {
    &SHARED.get().gic
}

/// The registers that say how addresses are translated.
pub(crate) fn paging(vcpu: &Vcpu) -> mmu::Registers {
    mmu::Registers {
        wide: start::boot().is_wide(),
        ..el1::paging(vcpu, &SHARED.get().identity)
    }
}

/// Each vCPU's switch.
pub(crate) fn power() -> &'static [Power] {
    &POWER[..start::boot().cpus as usize]
}

/// What is around the vCPU with this number, whose registers these are, for whoever has them in its place. It has the counter from now on.
pub(crate) fn machine_of(number: usize, vcpu: &mut Vcpu) -> el1::Machine<'static> {
    show_counter(vcpu);
    System::new(number).machine(vcpu)
}

/// Whether the VMM wants all vCPUs to stop, and by which number. It sends each an interrupt after it has said so, and that ends
/// ARM code and sleep.
pub(crate) fn park() -> Option<u32> {
    Some(log::shared().park.load(Acquire)).filter(|&number| number != 0)
}

/// Has vCPU `cpu` look at what waits for it: at its orders, or at the interrupt controller.
pub(crate) fn wake(cpu: usize) {
    call(1 << cpu);
}

/// The same for a set of them, a bit each by number.
fn call(cpus: u64) {
    if cpus != 0 {
        counts::calls(cpus);
        apic::send_set(patience::call(cpus), apic::LOOK);
    }
}

/// One vCPU's.
pub(crate) struct System {
    number: usize,
}

/// The time-stamp counter's value when the counter gets to `at`; 0 for never.
fn tsc(vcpu: &Vcpu, at: Option<u64>) -> u64 {
    at.map_or(0, |at| match timer::tsc(&vcpu.shown, at) {
        u64::MAX => 0,
        at => at,
    })
}

impl System {
    pub(crate) const fn new(number: usize) -> System {
        System { number }
    }

    fn machine(&self, vcpu: &Vcpu) -> el1::Machine<'static> {
        let shared = SHARED.get();
        el1::Machine {
            identity: &shared.identity,
            gic: &shared.gic,
            number: self.number,
            now: raised(timer::count(&vcpu.shown, x86::rdtsc())),
        }
    }

    /// The vCPU starts at `pc`, with this in X0.
    pub(crate) fn start(&mut self, vcpu: &mut Vcpu, pc: u64, x0: u64) {
        show_counter(vcpu);
        let machine = self.machine(vcpu);
        let kicks = el1::reset(vcpu, &machine, pc, x0);
        self.kick(vcpu, kicks);
        self.arm(vcpu, None);
    }

    /// Everything that may be asked for is to be looked at: what has changed before the vCPU could hear of it.
    pub(crate) fn attend_to_all(&mut self, vcpu: &mut Vcpu) {
        for vector in [abi::VECTOR, apic::TIMER, apic::LOOK] {
            percpu::me().mark(vector);
        }
        self.attend(vcpu);
    }

    /// Does what the marks ask for.
    pub(crate) fn attend(&mut self, vcpu: &mut Vcpu) {
        let marks = percpu::me().marks.take();
        let marked = |vector: u8| marks >> (vector - 0xe0) & 1 != 0;
        if marked(abi::VECTOR) {
            self.kick(vcpu, lines());
        }
        if marked(apic::TIMER) {
            // It may have come early: this goes by the clock, and tells the ARM system of nothing before its time.
            let next = timer::update(vcpu, &self.machine(vcpu));
            self.arm(vcpu, next);
        }
        if marked(apic::LOOK) {
            counts::heard();
            vcpu.private.pending |= el1::LOOK;
        }
    }

    /// The vCPU is to go on by `next`, and `at` is where that is. It goes elsewhere if there is an
    /// interrupt to take first.
    pub(crate) fn go_on(&self, vcpu: &mut Vcpu, at: u64, next: Next) -> Next {
        if !el1::due(vcpu) {
            return next;
        }
        vcpu.cpu.pc = at;
        let taken = el1::interrupt(vcpu, &SHARED.get().gic, self.number);
        if taken.is_some() {
            counts::interrupts();
        }
        taken.map_or(next, Next::Goto)
    }

    /// Whether there is what ends a `wfi`.
    pub(crate) fn wakes(&self, vcpu: &mut Vcpu) -> bool {
        el1::wakes(vcpu, &self.machine(vcpu))
    }

    pub(crate) fn read(&self, vcpu: &mut Vcpu, register: SysReg) -> Option<u64> {
        let read = el1::read(vcpu, &self.machine(vcpu), register);
        let value = read.map_err(|refused| self.missing(vcpu, refused)).ok();
        counts::reads(register, value);
        value
    }

    /// [`el1::quick`], and the same for the timer: what is read, if it is done. `None`: nothing has changed.
    pub(crate) fn quick(&mut self, vcpu: &mut Vcpu, register: SysReg, value: u64) -> Option<u64> {
        if register == SysReg::CNTV_TVAL_EL0 {
            // Its interrupt may wait behind it.
            return el1::masks_all(vcpu)
                .then(|| self.write(vcpu, register, value))?
                .map(|_| 0);
        }
        let (read, kicks) = el1::quick(vcpu, &SHARED.get().gic, self.number, register, value)?;
        self.kick_others(kicks);
        Some(read)
    }

    /// `None`: undefined here. What is left to do is only [`Effect::Paging`].
    pub(crate) fn write(
        &mut self,
        vcpu: &mut Vcpu,
        register: SysReg,
        value: u64,
    ) -> Option<Effect> {
        let written = el1::write(vcpu, &self.machine(vcpu), register, value);
        let effect = written
            .map_err(|refused| self.missing(vcpu, refused))
            .ok()?;
        let unmet = el1::unmet(register, value);
        if unmet != 0 {
            let key = Said::Unmet(register);
            let name = register.name(true).unwrap_or("a register");
            once(
                key,
                format_args!("{name} gets {value:#x}, of which {unmet:#x} does nothing"),
            );
        }
        match effect {
            Effect::Deadline(at) => self.arm(vcpu, at),
            Effect::Kicks(kicks) => self.kick(vcpu, kicks),
            Effect::Nothing | Effect::Reenter | Effect::Paging => return Some(effect),
        }
        Some(Effect::Nothing)
    }

    fn missing(&self, vcpu: &Vcpu, refused: el1::Refused) {
        if refused.why == Why::Missing {
            let key = Said::Register(refused.register, refused.write);
            let (number, pc) = (self.number, vcpu.cpu.pc);
            once(key, format_args!("vCPU {number} at {pc:#x}: {refused}"));
        }
    }

    /// Asks for the timer's interrupt when the counter gets to `at`. [`apic::TIMER`] may come earlier.
    fn arm(&self, vcpu: &mut Vcpu, at: Option<u64>) {
        let deadline = tsc(vcpu, at);
        counts::timer(deadline);
        if deadline != 0 {
            rest::deadline_by(&patience::Own, deadline);
        }
        self.tell_units(vcpu);
    }

    /// Tells units what they may do by themselves with the CPU's timer as it is set.
    pub(crate) fn tell_units(&self, vcpu: &mut Vcpu) {
        let set = percpu::me().timer.get();
        let from = (set != 0).then(|| timer::count(&vcpu.shown, set));
        timer::allow(vcpu, from);
    }

    /// Units write a deadline by themselves only while the CPU's timer comes no later than that. If they were told of a time that it has been put
    /// off from, such a deadline would pass unheard.
    #[cfg(feature = "selftest")]
    pub(crate) fn check_told(&self, vcpu: &mut Vcpu) {
        let me = percpu::me();
        // Its interrupt may just have come: then the vCPU is back at once, and asks for the next.
        let has_come = me.marks.get() >> (apic::TIMER - 0xe0) & 1 != 0;
        let (told, set) = (Place::TimerFrom.get(vcpu), me.timer.get());
        assert!(
            told == u64::MAX || has_come || set != 0 && timer::count(&vcpu.shown, set) <= told,
            "units were told that the timer comes by {told:#x}, and it is set for {set:#x}"
        );
    }

    /// The time-stamp counter's value at which there is something to do for the ARM timers; 0 if there is nothing.
    pub(crate) fn deadline(&self, vcpu: &Vcpu) -> u64 {
        tsc(vcpu, timer::next(vcpu))
    }

    /// Whether an interrupt waits for this vCPU to look, which is for the log alone.
    pub(crate) fn waits(&self) -> bool {
        SHARED.get().gic.waits(self.number)
    }

    /// Has [`late`] check what must hold when the vCPU has found nothing to do. An interrupt `may_wait` all the same.
    #[cfg(feature = "counts")]
    pub(crate) fn check(&self, vcpu: &Vcpu, may_wait: bool) {
        late::check(self.waits() && !may_wait);
        quiet::check(vcpu, self.deadline(vcpu));
    }

    fn kick(&self, vcpu: &mut Vcpu, kicks: Kicks) {
        if kicks.contains(self.number) {
            vcpu.private.pending |= el1::LOOK;
        }
        self.kick_others(kicks);
    }

    fn kick_others(&self, kicks: Kicks) {
        call(kicks.0 & !(1 << self.number));
    }
}

/// Has the vCPUs look that this is about, from an access of this one.
fn tell(kicks: Kicks) {
    let me = percpu::me();
    let system = System::new(me.number as usize);
    system.kick_others(kicks);
    if kicks.contains(system.number) {
        me.mark(apic::LOOK);
        me.way.note();
    }
}

/// Takes over the lines that the VMM has moved, and gives whom they are for.
fn lines() -> Kicks {
    let shared = log::shared();
    let words = shared.level.iter().zip(&shared.raised);
    words
        .take(start::boot().spis.div_ceil(64) as usize)
        .enumerate()
        .fold(Kicks::NONE, |kicks, (word, (level, raised))| {
            #[cfg(feature = "counts")]
            quiet::lines(word, raised.load(Relaxed));
            kicks | SHARED.get().gic.move_lines(word, level, raised)
        })
}

/// The same for a vCPU that is switched off and has run no ARM code yet, if the VMM has told it of any: it always tells the same vCPU. In
/// a machine that goes on from a state that one may be off, while others wait for their devices.
pub(crate) fn attend_while_off() {
    let me = percpu::me();
    let (marks, line) = (me.marks.get(), 1 << (abi::VECTOR - 0xe0));
    if marks & line != 0 {
        me.marks.set(marks & !line);
        System::new(me.number as usize).kick_others(lines());
    }
}

/// The lines have changed that `spi` is among, by a device that the monitor has itself.
pub(crate) fn moved(spi: u32) {
    let (shared, word) = (log::shared(), spi as usize / 64);
    if let (Some(level), Some(raised)) = (shared.level.get(word), shared.raised.get(word)) {
        tell(SHARED.get().gic.move_lines(word, level, raised));
    }
}

/// Whether the interrupt controller is at `pa`.
pub(crate) fn has(pa: u64) -> bool {
    frame(pa).is_some()
}

/// A read of a device that the monitor has itself; `None` if none of it is at `pa`.
pub(crate) fn load(pa: u64, bytes: usize) -> Option<u64> {
    let Some((frame, offset)) = frame(pa) else {
        return aes::access(pa, bytes, None);
    };
    let read = SHARED.get().gic.read(frame, offset, bytes as u32);
    Some(read.unwrap_or_else(|refused| {
        once(
            Said::Memory(pa, false),
            format_args!("{refused}: a read of {pa:#x}"),
        );
        0
    }))
}

/// The same for a write.
pub(crate) fn store(pa: u64, bytes: usize, value: u64) -> Option<()> {
    let Some((frame, offset)) = frame(pa) else {
        return aes::access(pa, bytes, Some(value)).map(drop);
    };
    match SHARED.get().gic.write(frame, offset, bytes as u32, value) {
        Ok(kicks) => tell(kicks),
        Err(refused) => once(
            Said::Memory(pa, true),
            format_args!("{refused}: {value:#x} to {pa:#x}"),
        ),
    }
    Some(())
}

fn frame(pa: u64) -> Option<(Frame, u32)> {
    const DISTRIBUTOR: u64 = 0x1_0000;
    let boot = start::boot();
    let redistributors = u64::from(boot.cpus) * u64::from(REDISTRIBUTOR_SIZE);
    [
        (Frame::Distributor, boot.gicd, DISTRIBUTOR),
        (Frame::Redistributors, boot.gicr, redistributors),
    ]
    .into_iter()
    .find_map(|(frame, at, len)| {
        let offset = pa.wrapping_sub(at);
        (offset < len).then_some((frame, offset as u32))
    })
}

/// What the log has a line about.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Said {
    Register(SysReg, bool),
    Unmet(SysReg),
    Memory(u64, bool),
    /// An AES engine that has been given to the VMM.
    Aes,
    Word(u32),
    /// Of `hvc`.
    Call(u32),
    /// Of a call that starts a vCPU.
    NoCpu(u64),
    /// The vector, whose code cannot be fetched.
    Vector(u64),
    /// The instruction that a vCPU doesn't get beyond.
    Stands(u64),
    Strayed,
}

/// Writes a line to the log the first time there is something to say about `what`.
pub(crate) fn once(what: Said, text: Arguments) {
    /// A guest that goes through all there is does not fill the log.
    const MOST: usize = 500;
    static ALL: Lock<Vec<Said>> = Lock::new(Vec::new());
    let mut all = ALL.lock();
    if all.len() < MOST && !all.contains(&what) {
        all.push(what);
        drop(all);
        log::say(text);
    }
}

/// If the instruction that cannot be fetched is an exception vector's, that goes on for ever. The log tells
/// of the exception that went there first.
pub(crate) fn tell_of_vector(vcpu: &Vcpu) {
    let word = |place: Place| vcpu.private.regs[place as usize];
    let vector = vcpu.cpu.pc;
    if vector & !0x780 == word(Place::Vbar) {
        let [esr, elr, far] = [Place::Esr, Place::Elr, Place::Far].map(word);
        once(
            Said::Vector(vector),
            format_args!(
                "the exception vector {vector:#x} cannot be fetched, for ESR {esr:#x} at {elr:#x}, FAR {far:#x}"
            ),
        );
    }
}

/// An access through a pointer with a tag was done by hand, which is slow. The log tells how many there
/// were, more and more seldom.
pub(crate) fn count_tagged(pc: u64) {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let count = COUNT.fetch_add(1, Relaxed) + 1;
    if count.is_power_of_two() && count.ilog2().is_multiple_of(4) {
        log::log!("{count} accesses through tagged pointers, the last at {pc:#x}");
    }
}
