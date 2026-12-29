//! The guest's interrupt controller: a GICv3 as Arm's specification (IHI 0069) describes it, in
//! software. It touches no hardware. The monitor brings it every access of the guest and every
//! change of a line, and it answers which vCPUs have to look.
//!
//! **What there is.** One security state (`GICD_CTLR.DS` is 1), affinity routing always on, SGIs 0
//! to 15 and PPIs 16 to 31 of each vCPU, up to 988 SPIs, groups 0 (FIQ) and 1 (IRQ), 5 priority bits
//! for all interrupts and in the CPU interface, system registers alone. There are no LPIs, no ITS, no
//! extended ranges, no NMIs and no message registers in the distributor.
//!
//! **Where the specification leaves a choice:**
//! - Of interrupts with equal priority, the one with the lowest number goes first.
//! - An interrupt for any vCPU (`GICD_IROUTER`'s routing mode) is offered to one: the first that
//!   takes part, counted from its number modulo the vCPUs. Those take part that are awake and have
//!   the interrupt's group on in `ICC_IGRPENn_EL1`.
//! - An interrupt whose group a vCPU has off does not hide less urgent ones from it.
//! - Acknowledging an interrupt also ends what a write to a set-pending register did.
//! - Every write has had its effect when the call returns, so the "write pending" bits read as 0.
//!
//! # What the monitor does
//!
//! Each vCPU has a flag of its own in the monitor, *look*. Calls that change something give back
//! [`Kicks`], the vCPUs whose flag is to be set, the caller's own among them: another's by an x86
//! interrupt, whose handler sets it.
//!
//! While *look* is set and the guest would take an interrupt (`PSTATE.I` or `F` clear), before it
//! goes on with guest code, and while it is set and the guest waits in `wfi`, the vCPU:
//! 1. clears *look*,
//! 2. calls [`Gic::signal`],
//! 3. if there is an answer, sets *look* again, and takes the exception if the mask allows it, or
//!    ends the `wfi` even if not.
//!
//! So a guest that unmasks interrupts, by `msr daifclr` or `eret`, asks again if it was told once
//! and could not act on it. Before `hlt`, *look* is tested with x86 interrupts off. No answer is good
//! for later: another vCPU may take an interrupt away again, and the guest must then see none.
//!
//! # What is locked and what is atomic
//!
//! Nothing is locked, and no call waits for another vCPU.
//! - An interrupt is one 64-bit word with all its state: its enable, group, priority, configuration,
//!   line, pending and active bits and its route. Each change of it is one compare and exchange, so
//!   two vCPUs never both acknowledge one interrupt, and one disabled before is not acknowledged.
//! - Each vCPU has a bit for every interrupt that may be waiting for it, so that acknowledging does
//!   not go through all of them. The word is the truth and the bit a hint: it is set after the word
//!   has changed, and is allowed to stay when the word changes back. `tell` clears those.
//! - What a CPU interface holds is written by its own vCPU alone and read by all.
//!
//! **Why no wake-up is lost.** All accesses are sequentially consistent, so there is one order of all
//! of them. A vCPU's interrupts are signalled or not by a handful of words, and whoever has written
//! one of these calls `tell` for that vCPU afterwards, which reads them all. The writer that comes
//! last in the one order reads the final value of each, and it is the one that finds the interrupt
//! signalled. On x86 only the stores cost more this way.
//!
//! **Why unneeded kicks are rare.** A vCPU is told only of an interrupt that its priority mask, its
//! running priority and its group enables let through at that moment. And it is not told again until
//! it has asked: `told` is what *look* will be, and `signal` clears it before it reads anything.
//!
//! Hot paths: [`Gic::read_register`] and [`Gic::write_register`] (IAR, EOIR, PMR, SGI1R),
//! [`Gic::move_lines`], [`Gic::set_ppi`] and [`Gic::signal`]. They go through one word of hints for
//! every 64 interrupts and through what waits.
#![no_std]

#[cfg(test)]
extern crate std;

mod atomic;
mod interface;
#[cfg(test)]
mod model;
#[cfg(test)]
mod races;
mod registers;
mod saved;
mod state;
#[cfg(test)]
mod tests;

use core::fmt;
use core::ops::{BitOr, BitOrAssign};
use core::sync::atomic::Ordering::SeqCst;

use atomic::{AtomicU32, AtomicU64};
use interface::{Active, Control, PRIORITY_BITS, PRIORITY_MASK};
use registers::Kind;
pub use saved::{Illegal, Own};
use state::{ACTIVE, EDGE, ENABLED, GROUP1, LATCH, LINE, State};

/// vCPUs at most.
pub const MAX_CPUS: usize = 64;
/// SPIs at most: 32 to 1019.
pub const MAX_SPIS: usize = 988;
/// Bytes of one vCPU's redistributor. They lie one after the other.
pub const REDISTRIBUTOR_SIZE: u32 = 0x2_0000;

/// The first SPI; those below belong to one vCPU each.
const SPIS_FROM: u32 = 32;
/// The first PPI; those below are SGIs.
const PPIS_FROM: u32 = 16;
/// "No interrupt" in the acknowledge registers.
const SPURIOUS: u64 = 1023;
/// 64 interrupts to a word, up to 1023.
const WORDS: usize = 16;

/// By which numbers the ARM system knows the vCPUs: what `MPIDR_EL1` shows, what an SGI and a route name, and by what `CPU_ON` calls them. It is the
/// machine's, as its description says the same numbers to the system. For up to 16 vCPUs they are the same in both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Numbering {
    /// 16 in Aff0, then on in Aff1: vCPU 16 is 0x100. An SGI's list has 16 values of Aff0, so each vCPU is in one. Most machines have it so.
    #[default]
    By16,
    /// All in Aff0: vCPU 16 is 0x10. An SGI for it says from which value on its list is, in the range selector.
    InARow,
}

impl Numbering {
    /// A vCPU's Aff3.Aff2.Aff1.Aff0.
    #[must_use]
    pub const fn affinity(self, cpu: usize) -> u32 {
        match self {
            Numbering::By16 => ((cpu >> 4) << 8 | cpu & 15) as u32,
            Numbering::InARow => cpu as u32,
        }
    }

    /// The vCPU that has this affinity, among so many.
    #[must_use]
    pub const fn vcpu(self, affinity: u32, cpus: usize) -> Option<usize> {
        let cpu = match self {
            Numbering::By16 => affinity >> 8 << 4 | affinity & 15,
            Numbering::InARow => affinity,
        } as usize;
        if cpu < cpus && self.affinity(cpu) == affinity {
            Some(cpu)
        } else {
            None
        }
    }

    /// The vCPUs that vCPU `from` names in this value for `ICC_SGI1R_EL1` or one of its like, a bit each. Some may not be there.
    #[must_use]
    pub fn receivers(self, from: usize, value: u64) -> u64 {
        if field(value, 40, 1) != 0 {
            // All but the sender.
            return !(1 << from);
        }
        let upper = field(value, 48, 8) << 16 | field(value, 32, 8) << 8 | field(value, 16, 8);
        let list = u64::from(field(value, 0, 16));
        let sixteen = match self {
            // What stands in the range selector is of no account, as the registers say that there is none.
            Numbering::By16 => upper,
            Numbering::InARow if upper == 0 => field(value, 44, 4),
            Numbering::InARow => return 0,
        };
        match sixteen {
            0..4 => list << (16 * sixteen),
            _ => 0,
        }
    }
}

/// The vCPUs that are to ask [`Gic::signal`], a bit each.
#[must_use = "a vCPU that is not told sleeps on"]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kicks(pub u64);

impl Kicks {
    pub const NONE: Kicks = Kicks(0);

    #[must_use]
    pub const fn contains(self, cpu: usize) -> bool {
        self.0 >> cpu & 1 != 0
    }

    pub fn cpus(self) -> impl Iterator<Item = usize> {
        bits(self.0)
    }
}

impl BitOr for Kicks {
    type Output = Kicks;
    fn bitor(self, other: Kicks) -> Kicks {
        Kicks(self.0 | other.0)
    }
}

impl BitOrAssign for Kicks {
    fn bitor_assign(&mut self, other: Kicks) {
        *self = *self | other;
    }
}

/// What a CPU interface signals to its vCPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    /// Group 1: an exception while `PSTATE.I` is 0.
    Irq,
    /// Group 0: an exception while `PSTATE.F` is 0.
    Fiq,
    /// The guest has put this vCPU's redistributor to sleep (`GICR_WAKER`), and an interrupt waits
    /// there. It ends a sleep by PSCI and is no exception.
    Wake,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    /// 64 KiB, at `Boot::gicd`.
    Distributor,
    /// [`REDISTRIBUTOR_SIZE`] for each vCPU, at `Boot::gicr`.
    Redistributors,
}

/// An access that does nothing and is worth a line in the log.
///
/// In memory it reads as zero and ignores what is written: the specification says so of reserved
/// offsets and leaves the rest open. A system register is undefined, so the guest gets that
/// exception.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused {
    pub register: &'static str,
    pub why: Why,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// There is none, in this controller or at all.
    Missing,
    /// It cannot be accessed in this size, or not at this offset.
    Size,
    ReadOnly,
    WriteOnly,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let why = match self.why {
            Why::Missing => "is not in this interrupt controller",
            Why::Size => "is not accessed in this size",
            Why::ReadOnly => "is not written",
            Why::WriteOnly => "is not read",
        };
        write!(f, "{} {why}", self.register)
    }
}

impl core::error::Error for Refused {}

/// An interrupt that something has asked for, for a log: [`Gic::standing`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    pub intid: u32,
    /// The vCPU that it is for. `None`: no vCPU takes part.
    pub target: Option<usize>,
    /// Its vCPU is to be given it, if that lets it in.
    pub wanted: bool,
    state: State,
}

impl fmt::Display for Standing {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} for ", self.intid)?;
        match self.target {
            Some(cpu) => write!(f, "vCPU {cpu}:")?,
            None => write!(f, "none:")?,
        }
        for (flag, name) in [
            (ENABLED, " on"),
            (LINE, " line"),
            (LATCH, " pending"),
            (ACTIVE, " active"),
            (EDGE, " edge"),
        ] {
            if self.state.has(flag) {
                f.write_str(name)?;
            }
        }
        write!(f, " priority {:#x}", self.state.priority())
    }
}

/// More vCPUs or SPIs than a controller can have, or no vCPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadSize {
    pub cpus: usize,
    pub spis: usize,
}

impl fmt::Display for BadSize {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "an interrupt controller for {} vCPUs and {} SPIs: it can have 1 to {MAX_CPUS} and up to {MAX_SPIS}",
            self.cpus, self.spis
        )
    }
}

impl core::error::Error for BadSize {}

/// One SPI's memory.
pub struct Spi(AtomicU64);

impl Spi {
    #[must_use]
    pub const fn new() -> Spi {
        Spi(AtomicU64::new(State::RESET.0))
    }
}

impl Default for Spi {
    fn default() -> Spi {
        Spi::new()
    }
}

/// One vCPU's redistributor and CPU interface. On cache lines of its own, as its vCPU writes it at a
/// high rate.
#[repr(align(64))]
pub struct Cpu {
    /// [`Active`]
    active: AtomicU64,
    /// [`Control`]
    control: AtomicU32,
    /// The [`Signal`]s this vCPU has been told of since it last asked, a bit each.
    told: AtomicU32,
    /// Which words of `hints` may have a bit, a bit each: nobody reads the others.
    hinted: AtomicU32,
    /// Interrupts that may be waiting for it, by their numbers.
    hints: [AtomicU64; WORDS],
    /// Its SGIs and PPIs.
    private: [AtomicU64; SPIS_FROM as usize],
}

impl Cpu {
    #[must_use]
    pub const fn new() -> Cpu {
        let mut private = [const { AtomicU64::new(State::RESET.0) }; SPIS_FROM as usize];
        let mut sgi = 0;
        while sgi < PPIS_FROM as usize {
            private[sgi] = AtomicU64::new(State::SGI.0);
            sgi += 1;
        }
        Cpu {
            active: AtomicU64::new(0),
            control: AtomicU32::new(Control::RESET.0),
            told: AtomicU32::new(0),
            hinted: AtomicU32::new(0),
            hints: [const { AtomicU64::new(0) }; WORDS],
            private,
        }
    }

    fn active(&self) -> Active {
        Active(self.active.load(SeqCst))
    }

    fn control(&self) -> Control {
        Control(self.control.load(SeqCst))
    }

    /// This interrupt may be waiting.
    fn hint(&self, intid: u32) {
        let at = intid / 64;
        self.hints[at as usize].fetch_or(1 << (intid % 64), SeqCst);
        // In this order. Whoever clears the bit looks at the word again behind that.
        if self.hinted.load(SeqCst) & 1 << at == 0 {
            self.hinted.fetch_or(1 << at, SeqCst);
        }
    }

    /// The words of `hints` that may have a bit.
    fn hinted(&self) -> impl Iterator<Item = (usize, &AtomicU64)> {
        let some = bits(self.hinted.load(SeqCst).into());
        some.filter_map(|at| Some((at, self.hints.get(at)?)))
    }
}

impl Default for Cpu {
    fn default() -> Cpu {
        Cpu::new()
    }
}

/// An interrupt that exists.
#[derive(Clone, Copy)]
enum Id {
    Private { cpu: usize, intid: u32 },
    Shared { intid: u32 },
}

impl Id {
    fn intid(self) -> u32 {
        match self {
            Id::Private { intid, .. } | Id::Shared { intid } => intid,
        }
    }
}

/// The lines of 64 SPIs, as [`Gic::move_lines`] last took them over.
struct Lines {
    /// How often it has been called since the one who is at it began.
    calls: AtomicU64,
    level: AtomicU64,
}

/// The interrupt controller. The crate's docs say how it is used. A vCPU number that is not below
/// `cpus` is the caller's mistake and ends in a panic.
pub struct Gic<'a> {
    cpus: &'a [Cpu],
    spis: &'a [Spi],
    numbering: Numbering,
    /// The groups that are on in `GICD_CTLR`, a bit each.
    distributed: AtomicU32,
    /// vCPUs whose redistributors are awake.
    awake: AtomicU64,
    /// By group, the vCPUs that have it on in `ICC_IGRPENn_EL1`.
    enabled: [AtomicU64; 2],
    lines: [Lines; WORDS],
}

impl<'a> Gic<'a> {
    /// A controller after a reset, for as many vCPUs and SPIs as there is memory for. The memory has
    /// to be new.
    pub const fn new(cpus: &'a [Cpu], spis: &'a [Spi]) -> Result<Gic<'a>, BadSize> {
        if cpus.is_empty() || cpus.len() > MAX_CPUS || spis.len() > MAX_SPIS {
            return Err(BadSize {
                cpus: cpus.len(),
                spis: spis.len(),
            });
        }
        Ok(Gic {
            cpus,
            spis,
            numbering: Numbering::By16,
            distributed: AtomicU32::new(0),
            awake: AtomicU64::new(0),
            enabled: [const { AtomicU64::new(0) }; 2],
            lines: [const {
                Lines {
                    calls: AtomicU64::new(0),
                    level: AtomicU64::new(0),
                }
            }; WORDS],
        })
    }

    /// The same with vCPUs that are numbered so. Up to 16 are the same machine in both, which has no range selector: what stands there is of no
    /// account.
    #[must_use]
    pub const fn numbered(mut self, numbering: Numbering) -> Gic<'a> {
        self.numbering = match numbering {
            Numbering::InARow if self.cpus.len() > 16 => numbering,
            _ => Numbering::By16,
        };
        self
    }

    #[must_use]
    pub const fn numbering(&self) -> Numbering {
        self.numbering
    }

    /// Whether some Aff0 is over 15, so that an SGI needs the range selector.
    fn has_ranges(&self) -> bool {
        self.numbering == Numbering::InARow
    }

    /// What `cpu` is signalled now, for this vCPU itself to ask. The crate's docs say when.
    #[must_use]
    pub fn signal(&self, cpu: usize) -> Option<Signal> {
        let told = &self.cpus[cpu].told;
        // First, so that a change this call does not see brings a new kick.
        told.store(0, SeqCst);
        self.tidy(cpu);
        let signal = self.signalled(cpu)?;
        told.fetch_or(1 << signal as u32, SeqCst);
        Some(signal)
    }

    /// Whether [`Gic::signal`] would have an answer now. It changes nothing, so whoever sends an interrupt still tells the
    /// vCPU. For what watches over that alone: a vCPU that asks this and sleeps may sleep too long.
    #[must_use]
    pub fn waits(&self, cpu: usize) -> bool {
        self.signalled(cpu).is_some()
    }

    /// The interrupts whose line is high, that are pending or that are active, whether or not they are on: the SPIs, or
    /// one vCPU's own. For a log: others may change them meanwhile.
    pub fn standing(&self, cpu: Option<usize>) -> impl Iterator<Item = Standing> {
        let all = match cpu {
            Some(_) => 0..SPIS_FROM,
            None => SPIS_FROM..SPIS_FROM + self.spis.len() as u32,
        };
        all.filter_map(move |intid| {
            let id = self.id(cpu, intid)?;
            let state = self.state(id);
            (state.has(LINE) || state.has(LATCH) || state.has(ACTIVE)).then(|| Standing {
                intid,
                target: self.target(id, state),
                wanted: state.wanted(),
                state,
            })
        })
    }

    /// The priority mask of `cpu`, for a log.
    #[must_use]
    pub fn mask(&self, cpu: usize) -> u8 {
        self.cpus[cpu].control().mask()
    }

    /// The line of a PPI, for example a timer's. Only one caller at a time for each PPI: its vCPU.
    pub fn set_ppi(&self, cpu: usize, intid: u32, high: bool) -> Kicks {
        assert!(
            (PPIS_FROM..SPIS_FROM).contains(&intid),
            "interrupt {intid} is no PPI"
        );
        self.change(Id::Private { cpu, intid }, |state| {
            state.with_line(high, high && !state.line())
        })
    }

    /// Takes over the lines of the 64 SPIs from interrupt `32 + 64 * word` on, as the VMM left them
    /// in `level`, and with them the rises it noted in `raised`, which this clears. For a line that
    /// has gone up and down again since, an edge-triggered interrupt still becomes pending.
    ///
    /// To be called after every change the VMM announces, by any vCPU. If one is at it already, that
    /// one goes round once more, and this call does nothing. So a line that has gone down may still
    /// be high here for a moment, as behind a slow bus, and its interrupt be taken once more.
    pub fn move_lines(&self, word: usize, level: &AtomicU64, raised: &AtomicU64) -> Kicks {
        let mut kicks = Kicks::NONE;
        let Some(lines) = self.lines.get(word) else {
            return kicks;
        };
        if lines.calls.fetch_add(1, SeqCst) != 0 {
            return kicks;
        }
        loop {
            let calls = lines.calls.load(SeqCst);
            let raised = raised.swap(0, SeqCst);
            let level = level.load(SeqCst);
            let moved = lines.level.swap(level, SeqCst) ^ level | raised;
            for bit in bits(moved) {
                let intid = SPIS_FROM + (64 * word + bit) as u32;
                if let Some(id) = self.id(None, intid) {
                    let [high, rose] = [level, raised].map(|word| word >> bit & 1 != 0);
                    kicks |= self.change(id, |state| state.with_line(high, rose));
                }
            }
            if lines
                .calls
                .compare_exchange(calls, 0, SeqCst, SeqCst)
                .is_ok()
            {
                return kicks;
            }
        }
    }

    /// The CPU interface as a reset of `cpu` leaves it, for the start of a vCPU by PSCI. Its
    /// redistributor stays as it is.
    pub fn reset_interface(&self, cpu: usize) -> Kicks {
        self.cpus[cpu].control.store(Control::RESET.0, SeqCst);
        self.cpus[cpu].active.store(0, SeqCst);
        self.enable_group(cpu, 0, false) | self.enable_group(cpu, 1, false)
    }
}

/// Finding and signalling.
impl Gic<'_> {
    /// Interrupt numbers below this exist, but for the last SPIs where their count is no multiple
    /// of 32.
    fn intids(&self) -> u32 {
        (SPIS_FROM + self.spis.len() as u32).next_multiple_of(32)
    }

    /// The interrupt with this number as `cpu` sees it, or as the distributor does, which has the
    /// SPIs alone.
    fn id(&self, cpu: Option<usize>, intid: u32) -> Option<Id> {
        if intid < SPIS_FROM {
            return cpu.map(|cpu| Id::Private { cpu, intid });
        }
        let spi = (intid - SPIS_FROM) as usize;
        (spi < self.spis.len()).then_some(Id::Shared { intid })
    }

    fn cell(&self, id: Id) -> &AtomicU64 {
        match id {
            Id::Private { cpu, intid } => &self.cpus[cpu].private[intid as usize],
            Id::Shared { intid } => &self.spis[(intid - SPIS_FROM) as usize].0,
        }
    }

    fn state(&self, id: Id) -> State {
        State(self.cell(id).load(SeqCst))
    }

    /// The vCPU an interrupt is for.
    fn target(&self, id: Id, state: State) -> Option<usize> {
        let intid = match id {
            Id::Private { cpu, .. } => return Some(cpu),
            Id::Shared { intid } => intid as usize,
        };
        if state.any() {
            let part = self.awake.load(SeqCst) & self.enabled[state.group()].load(SeqCst);
            let first = intid % self.cpus.len();
            let from_first = part.rotate_right(first as u32);
            return (part != 0).then(|| (first + from_first.trailing_zeros() as usize) % 64);
        }
        self.numbering.vcpu(state.affinity(), self.cpus.len())
    }

    /// The state of an interrupt that waits for `cpu`.
    fn waiting(&self, cpu: usize, intid: u32) -> Option<State> {
        let id = self.id(Some(cpu), intid)?;
        let state = self.state(id);
        (state.wanted() && self.target(id, state) == Some(cpu)).then_some(state)
    }

    /// The one way an interrupt changes. Tells the vCPU it waits for now, and the one it waited for
    /// before, as it may have hidden another interrupt there.
    fn change(&self, id: Id, how: impl Fn(State) -> State) -> Kicks {
        let cell = self.cell(id);
        let mut old = self.state(id);
        let new = loop {
            let new = how(old);
            if new == old {
                // An SGI that waits already. What its sender has stored before is seen by whoever takes it, only because
                // the DSB that has to come before it is a locked operation: this load is none.
                return Kicks::NONE;
            }
            match cell.compare_exchange_weak(old.0, new.0, SeqCst, SeqCst) {
                Ok(_) => break new,
                Err(now) => old = State(now),
            }
        };
        let mut kicks = self.offer(id, new);
        let target = |state: State| state.wanted().then(|| self.target(id, state)).flatten();
        if let Some(before) = target(old)
            && target(new) != Some(before)
        {
            kicks |= self.tell(before);
        }
        kicks
    }

    fn offer(&self, id: Id, state: State) -> Kicks {
        if !state.wanted() {
            return Kicks::NONE;
        }
        let Some(cpu) = self.target(id, state) else {
            return Kicks::NONE;
        };
        self.cpus[cpu].hint(id.intid());
        self.tell(cpu)
    }

    /// Has `cpu` told if an interrupt is signalled to it that it has not been told of. To be called
    /// after every write of something that [`Gic::signalled`] reads.
    fn tell(&self, cpu: usize) -> Kicks {
        self.tidy(cpu);
        let Some(signal) = self.signalled(cpu) else {
            return Kicks::NONE;
        };
        let bit = 1 << signal as u32;
        if self.cpus[cpu].told.fetch_or(bit, SeqCst) & bit != 0 {
            return Kicks::NONE;
        }
        Kicks(1 << cpu)
    }

    /// Clears the hints of interrupts that do not wait for `cpu` any more.
    ///
    /// One may have come back in between, and its hint must then be there again. As others may miss
    /// it meanwhile, the caller looks at everything afterwards.
    fn tidy(&self, cpu: usize) {
        let own = &self.cpus[cpu];
        for (at, word) in own.hinted() {
            for bit in bits(word.load(SeqCst)) {
                let intid = (64 * at + bit) as u32;
                if self.waiting(cpu, intid).is_none() {
                    word.fetch_and(!(1 << bit), SeqCst);
                    if self.waiting(cpu, intid).is_some() {
                        // Somebody else may have found no bit in between.
                        own.hint(intid);
                    }
                }
            }
            if word.load(SeqCst) == 0 {
                own.hinted.fetch_and(!(1 << at), SeqCst);
                if word.load(SeqCst) != 0 {
                    own.hinted.fetch_or(1 << at, SeqCst);
                }
            }
        }
    }

    /// The groups whose interrupts reach `cpu`, a bit each.
    fn groups(&self, cpu: usize) -> u32 {
        let on = |group: usize| (self.enabled[group].load(SeqCst) >> cpu & 1) as u32;
        self.distributed.load(SeqCst) & (on(0) | on(1) << 1)
    }

    fn is_awake(&self, cpu: usize) -> bool {
        self.awake.load(SeqCst) >> cpu & 1 != 0
    }

    /// The most urgent interrupt in `groups` that waits for `cpu`.
    fn first(&self, cpu: usize, groups: u32) -> Option<(u32, State)> {
        let mut first: Option<(u32, State)> = None;
        for (at, word) in self.cpus[cpu].hinted() {
            for bit in bits(word.load(SeqCst)) {
                let intid = (64 * at + bit) as u32;
                if let Some(state) = self.waiting(cpu, intid)
                    && groups >> state.group() & 1 != 0
                    && first.is_none_or(|(_, best)| state.priority() < best.priority())
                {
                    first = Some((intid, state));
                }
            }
        }
        first
    }

    /// The interrupt that `cpu`'s interface signals.
    fn signalled_interrupt(&self, cpu: usize) -> Option<(u32, State)> {
        let first = self.first(cpu, self.groups(cpu))?;
        let Cpu {
            control, active, ..
        } = &self.cpus[cpu];
        let [control, active] = [u64::from(control.load(SeqCst)), active.load(SeqCst)];
        Control(control as u32)
            .admits(first.1, Active(active))
            .then_some(first)
    }

    fn signalled(&self, cpu: usize) -> Option<Signal> {
        if !self.is_awake(cpu) {
            let first = self.first(cpu, self.distributed.load(SeqCst));
            return first.map(|_| Signal::Wake);
        }
        let (_, state) = self.signalled_interrupt(cpu)?;
        Some(if state.group() == 0 {
            Signal::Fiq
        } else {
            Signal::Irq
        })
    }

    /// Offers the interrupts for any vCPU anew, after a change of who takes part.
    fn offer_any(&self) -> Kicks {
        let mut kicks = Kicks::NONE;
        let mut some = false;
        for intid in SPIS_FROM..SPIS_FROM + self.spis.len() as u32 {
            let id = Id::Shared { intid };
            let state = self.state(id);
            if state.any() && state.wanted() {
                some = true;
                kicks |= self.offer(id, state);
            }
        }
        // One may have been taken from any of them, and have hidden another there.
        if some {
            kicks |= self.tell_all();
        }
        kicks
    }

    fn tell_all(&self) -> Kicks {
        (0..self.cpus.len()).fold(Kicks::NONE, |kicks, cpu| kicks | self.tell(cpu))
    }
}

/// The registers in memory.
impl Gic<'_> {
    /// A read of 1, 4 or 8 bytes at `offset` from the start of `frame`, by any vCPU.
    pub fn read(&self, frame: Frame, offset: u32, size: u32) -> Result<u64, Refused> {
        let (owner, offset) = self.owner(frame, offset)?;
        let row = registers::find(frame, offset, size)?;
        let at = offset - row.from;
        // Where `cpu` is used, the register is one of the redistributor.
        let cpu = owner.unwrap_or(0);
        Ok(match row.kind {
            Kind::DistributorControl => {
                // One security state, affinity routing.
                u64::from(1 << 6 | 1 << 4 | self.distributed.load(SeqCst))
            }
            Kind::DistributorType => {
                // Affinity 3 may be other than 0 and interrupt numbers have 10 bits.
                let ranges = u32::from(self.has_ranges()) << 26;
                u64::from(ranges | 1 << 24 | 9 << 19 | (self.intids() / 32 - 1))
            }
            // Arm's JEP106 code, as we have none, and product 0, which it does not use.
            Kind::Implementer => 0x43b,
            Kind::Identity => identity(owner, at),
            Kind::RedistributorType => {
                let last = cpu + 1 == self.cpus.len();
                let affinity = self.numbering.affinity(cpu);
                let value = u64::from(affinity) << 32 | (cpu as u64) << 8 | u64::from(last) << 4;
                part(value, at, size)
            }
            Kind::Waker => {
                // ChildrenAsleep follows ProcessorSleep at once.
                if self.is_awake(cpu) { 0 } else { 0b110 }
            }
            Kind::RedistributorControl | Kind::Zero | Kind::Missing => 0,
            Kind::Group => self.gather(row.name, owner, at, |state| state.has(GROUP1))?,
            Kind::SetEnable | Kind::ClearEnable => {
                self.gather(row.name, owner, at, |state| state.has(ENABLED))?
            }
            Kind::SetPending | Kind::ClearPending => {
                self.gather(row.name, owner, at, State::pending)?
            }
            Kind::SetActive | Kind::ClearActive => {
                self.gather(row.name, owner, at, |state| state.has(ACTIVE))?
            }
            Kind::Priority => self.fields(row.name, owner, at, size, 8, |state| {
                u64::from(state.priority())
            })?,
            Kind::Config => self.fields(row.name, owner, at * 4, 16, 2, |state| {
                u64::from(state.has(EDGE)) << 1
            })?,
            Kind::Route => self
                .route(row.name, at)?
                .map_or(0, |id| part(self.state(id).route(), at, size)),
        })
    }

    /// A write of 1, 4 or 8 bytes at `offset` from the start of `frame`, by any vCPU.
    pub fn write(
        &self,
        frame: Frame,
        offset: u32,
        size: u32,
        value: u64,
    ) -> Result<Kicks, Refused> {
        let (owner, offset) = self.owner(frame, offset)?;
        let row = registers::find(frame, offset, size)?;
        let at = offset - row.from;
        let mut kicks = Kicks::NONE;
        // For each bit that is 1.
        let set = |flag, on| {
            self.each(row.name, owner, at * 8, 32, |bit, id| {
                if value >> bit & 1 == 0 {
                    return Kicks::NONE;
                }
                self.change(id, |state| state.with(flag, on))
            })
        };
        match row.kind {
            Kind::DistributorControl => {
                self.distributed.store(value as u32 & 3, SeqCst);
                kicks = self.tell_all();
            }
            Kind::Waker => {
                let cpu = owner.unwrap_or(0);
                if value & 2 == 0 {
                    self.awake.fetch_or(1 << cpu, SeqCst);
                } else {
                    self.awake.fetch_and(!(1 << cpu), SeqCst);
                }
                kicks = self.tell(cpu) | self.offer_any();
            }
            Kind::Group => {
                kicks = self.each(row.name, owner, at * 8, 32, |bit, id| {
                    self.change(id, |state| state.with(GROUP1, value >> bit & 1 != 0))
                })?;
            }
            Kind::SetEnable => kicks = set(ENABLED, true)?,
            Kind::ClearEnable => kicks = set(ENABLED, false)?,
            Kind::SetPending => kicks = set(LATCH, true)?,
            // A level that is high keeps its interrupt pending.
            Kind::ClearPending => kicks = set(LATCH, false)?,
            Kind::SetActive => kicks = set(ACTIVE, true)?,
            Kind::ClearActive => kicks = set(ACTIVE, false)?,
            Kind::Priority => {
                kicks = self.each(row.name, owner, at, size, |byte, id| {
                    let priority = (value >> (8 * byte)) as u8 & PRIORITY_MASK;
                    self.change(id, |state| state.with_priority(priority))
                })?;
            }
            Kind::Config => {
                kicks = self.each(row.name, owner, at * 4, 16, |field, id| {
                    // SGIs are always edges.
                    if id.intid() < PPIS_FROM {
                        return Kicks::NONE;
                    }
                    let edge = value >> (2 * field + 1) & 1 != 0;
                    self.change(id, |state| state.with(EDGE, edge))
                })?;
            }
            Kind::Route => {
                if let Some(id) = self.route(row.name, at)? {
                    kicks = self.change(id, |state| {
                        state.with_route(match (size, at % 8) {
                            (8, _) => value,
                            (_, 0) => state.route() >> 32 << 32 | value & 0xffff_ffff,
                            _ => state.route() & 0xffff_ffff | value << 32,
                        })
                    });
                }
            }
            // Read only, or without a bit that can be written.
            Kind::DistributorType
            | Kind::RedistributorControl
            | Kind::RedistributorType
            | Kind::Implementer
            | Kind::Identity
            | Kind::Zero
            | Kind::Missing => {}
        }
        Ok(kicks)
    }

    /// The vCPU whose redistributor an offset is in, and the offset in there.
    fn owner(&self, frame: Frame, offset: u32) -> Result<(Option<usize>, u32), Refused> {
        if frame == Frame::Distributor {
            return Ok((None, offset));
        }
        let cpu = (offset / REDISTRIBUTOR_SIZE) as usize;
        if cpu >= self.cpus.len() {
            return Err(Refused {
                register: "the redistributor of no vCPU",
                why: Why::Missing,
            });
        }
        Ok((Some(cpu), offset % REDISTRIBUTOR_SIZE))
    }

    /// Does `what` to the `count` interrupts from `first` on that a register is about, with their
    /// places in it. It has nothing for interrupts that do not exist, and is missing itself where
    /// `GICD_TYPER` says so.
    fn each(
        &self,
        register: &'static str,
        owner: Option<usize>,
        first: u32,
        count: u32,
        mut what: impl FnMut(u32, Id) -> Kicks,
    ) -> Result<Kicks, Refused> {
        if first >= self.intids() {
            return Err(Refused {
                register,
                why: Why::Missing,
            });
        }
        let mut kicks = Kicks::NONE;
        for place in 0..count {
            if let Some(id) = self.id(owner, first + place) {
                kicks |= what(place, id);
            }
        }
        Ok(kicks)
    }

    /// Reads a field of `width` bits for each of `count` interrupts.
    fn fields(
        &self,
        register: &'static str,
        owner: Option<usize>,
        first: u32,
        count: u32,
        width: u32,
        field: impl Fn(State) -> u64,
    ) -> Result<u64, Refused> {
        let mut value = 0;
        self.each(register, owner, first, count, |place, id| {
            value |= field(self.state(id)) << (width * place);
            Kicks::NONE
        })
        .map(|_| value)
    }

    /// Reads a register with a bit for each of 32 interrupts.
    fn gather(
        &self,
        register: &'static str,
        owner: Option<usize>,
        at: u32,
        flag: impl Fn(State) -> bool,
    ) -> Result<u64, Refused> {
        self.fields(register, owner, at * 8, 32, 1, |state| {
            u64::from(flag(state))
        })
    }

    /// The SPI whose `GICD_IROUTER` is `at` bytes behind the first.
    fn route(&self, register: &'static str, at: u32) -> Result<Option<Id>, Refused> {
        let intid = SPIS_FROM + at / 8;
        if intid >= self.intids() {
            return Err(Refused {
                register,
                why: Why::Missing,
            });
        }
        Ok(self.id(None, intid))
    }
}

/// The part of a 64-bit register that an access of `size` bytes reads.
fn part(value: u64, at: u32, size: u32) -> u64 {
    if size == 8 {
        value
    } else {
        value >> (8 * (at % 8)) & 0xffff_ffff
    }
}

/// The identification registers from offset 0xffd0 on, in Arm's scheme (section 12.1.13). They say
/// that this is a GICv3, and which part of one.
fn identity(owner: Option<usize>, at: u32) -> u64 {
    let part = if owner.is_none() { 0x92 } else { 0x93 };
    // PIDR4 to 7, PIDR0 to 3, CIDR0 to 3.
    let registers = [0x44, 0, 0, 0, part, 0xb4, 0x3b, 0, 0x0d, 0xf0, 0x05, 0xb1];
    registers.get(at as usize / 4).copied().unwrap_or(0)
}

/// A system register's number: op0, op1, CRn, CRm and op2 as in `MRS` and `MSR`, bits 20 to 5.
/// All of them have op0 = 3 and op1 = 0.
const fn number(crn: u16, crm: u16, op2: u16) -> u16 {
    3 << 14 | crn << 7 | crm << 3 | op2
}

const PMR: u16 = number(4, 6, 0);
const IAR0: u16 = number(12, 8, 0);
const EOIR0: u16 = number(12, 8, 1);
const HPPIR0: u16 = number(12, 8, 2);
const BPR0: u16 = number(12, 8, 3);
const AP0R0: u16 = number(12, 8, 4);
const AP0R3: u16 = number(12, 8, 7);
const AP1R0: u16 = number(12, 9, 0);
const AP1R3: u16 = number(12, 9, 3);
const NMIAR1: u16 = number(12, 9, 5);
const DIR: u16 = number(12, 11, 1);
const RPR: u16 = number(12, 11, 3);
const SGI1R: u16 = number(12, 11, 5);
const ASGI1R: u16 = number(12, 11, 6);
const SGI0R: u16 = number(12, 11, 7);
const IAR1: u16 = number(12, 12, 0);
const EOIR1: u16 = number(12, 12, 1);
const HPPIR1: u16 = number(12, 12, 2);
const BPR1: u16 = number(12, 12, 3);
const CTLR: u16 = number(12, 12, 4);
const SRE: u16 = number(12, 12, 5);
const IGRPEN0: u16 = number(12, 12, 6);
const IGRPEN1: u16 = number(12, 12, 7);

/// The system registers. A register's `number` is op0, op1, CRn, CRm and op2 as in `MRS` and `MSR`,
/// bits 20 to 5.
impl Gic<'_> {
    /// An `MRS` of an `ICC_*_EL1` register, by `cpu` itself.
    pub fn read_register(&self, cpu: usize, number: u16) -> Result<u64, Refused> {
        let own = &self.cpus[cpu];
        Ok(match number {
            IAR0 => self.acknowledge(cpu, 0),
            IAR1 => self.acknowledge(cpu, 1),
            HPPIR0 => self.first_pending(cpu, 0),
            HPPIR1 => self.first_pending(cpu, 1),
            PMR => own.control().mask().into(),
            RPR => own.active().priority().into(),
            BPR0 => own.control().point(0).into(),
            BPR1 => own.control().point(1).into(),
            AP0R0 => own.active().of(0).into(),
            AP1R0 => own.active().of(1).into(),
            // Affinity 3 may be other than 0; 16 bits of interrupt number.
            CTLR => {
                let ranges = u32::from(self.has_ranges()) << 18;
                u64::from(ranges | 1 << 15 | (PRIORITY_BITS - 1) << 8 | own.control().mode())
            }
            // The system registers are always on, and there is no bypass.
            SRE => 0b111,
            IGRPEN0 => self.enabled[0].load(SeqCst) >> cpu & 1,
            IGRPEN1 => self.enabled[1].load(SeqCst) >> cpu & 1,
            _ => return Err(refused_register(number)),
        })
    }

    /// An `MSR` to an `ICC_*_EL1` register, by `cpu` itself.
    pub fn write_register(&self, cpu: usize, number: u16, value: u64) -> Result<Kicks, Refused> {
        let own = &self.cpus[cpu];
        let control = own.control();
        let set_control = |new: Control| {
            own.control.store(new.0, SeqCst);
            self.tell(cpu)
        };
        let set_active = |new: Active| {
            own.active.store(new.0, SeqCst);
            self.tell(cpu)
        };
        Ok(match number {
            EOIR0 => self.end(cpu, 0, value),
            EOIR1 => self.end(cpu, 1, value),
            DIR => self.deactivate(cpu, value),
            PMR => set_control(control.with_mask(value as u8)),
            BPR0 => set_control(control.with_point(0, value as u32)),
            BPR1 => set_control(control.with_point(1, value as u32)),
            CTLR => set_control(control.with_mode(value as u32)),
            AP0R0 => set_active(own.active().with(0, value as u32)),
            AP1R0 => set_active(own.active().with(1, value as u32)),
            SRE => Kicks::NONE,
            IGRPEN0 => self.enable_group(cpu, 0, value & 1 != 0),
            IGRPEN1 => self.enable_group(cpu, 1, value & 1 != 0),
            // With one security state, this one reaches interrupts of both groups and the other two
            // those of group 0 alone (table 12-14).
            SGI1R => self.send(cpu, value, true),
            SGI0R | ASGI1R => self.send(cpu, value, false),
            _ => return Err(refused_register(number)),
        })
    }

    /// `MRS` of `ICC_IAR0_EL1` or `ICC_IAR1_EL1`, by `group`.
    ///
    /// Tells nobody: this was the most urgent interrupt of those waiting, and none of the others is
    /// above the priority that runs now.
    #[must_use]
    pub fn acknowledge(&self, cpu: usize, group: usize) -> u64 {
        let own = &self.cpus[cpu];
        loop {
            if !self.is_awake(cpu) {
                return SPURIOUS;
            }
            let Some((intid, state)) = self.signalled_interrupt(cpu) else {
                return SPURIOUS;
            };
            let Some(id) = self.id(Some(cpu), intid).filter(|_| state.group() == group) else {
                return SPURIOUS;
            };
            // If the interrupt has changed in any way, or another vCPU has taken it, all is looked at
            // again.
            if self
                .cell(id)
                .compare_exchange(state.0, state.acknowledged().0, SeqCst, SeqCst)
                .is_ok()
            {
                let active = own.active().raised(state, own.control());
                own.active.store(active.0, SeqCst);
                return intid.into();
            }
        }
    }

    fn first_pending(&self, cpu: usize, group: usize) -> u64 {
        if !self.is_awake(cpu) {
            return SPURIOUS;
        }
        self.first(cpu, self.groups(cpu))
            .filter(|(_, state)| state.group() == group)
            .map_or(SPURIOUS, |(intid, _)| intid.into())
    }

    /// The interrupt a write to an end or deactivate register names. The special numbers, and those
    /// of no interrupt, are ignored.
    fn named(&self, cpu: usize, value: u64) -> Option<Id> {
        self.id(Some(cpu), value as u32 & 0xff_ffff)
    }

    /// `MSR` of `ICC_EOIR0_EL1` or `ICC_EOIR1_EL1`, by `group`.
    pub fn end(&self, cpu: usize, group: usize, value: u64) -> Kicks {
        let own = &self.cpus[cpu];
        let active = own.active();
        let Some(id) = self.named(cpu, value) else {
            return Kicks::NONE;
        };
        if active.group() != Some(group) {
            return Kicks::NONE;
        }
        own.active.store(active.dropped(group).0, SeqCst);
        let mut kicks = Kicks::NONE;
        if !own.control().split_end() {
            kicks = self.change(id, |state| {
                state.with(ACTIVE, state.has(ACTIVE) && state.group() != group)
            });
        }
        kicks | self.tell(cpu)
    }

    fn deactivate(&self, cpu: usize, value: u64) -> Kicks {
        match self.named(cpu, value) {
            Some(id) if self.cpus[cpu].control().split_end() => {
                self.change(id, |state| state.with(ACTIVE, false))
            }
            _ => Kicks::NONE,
        }
    }

    fn enable_group(&self, cpu: usize, group: usize, on: bool) -> Kicks {
        let word = &self.enabled[group];
        let bit = 1 << cpu;
        let old = if on {
            word.fetch_or(bit, SeqCst)
        } else {
            word.fetch_and(!bit, SeqCst)
        };
        if (old & bit != 0) == on {
            return Kicks::NONE;
        }
        self.tell(cpu) | self.offer_any()
    }

    /// `MSR` of `ICC_SGI1R_EL1`, or with `group1` false of one of the two others.
    pub fn send(&self, from: usize, value: u64, group1: bool) -> Kicks {
        let intid = field(value, 24, 4);
        let mut kicks = Kicks::NONE;
        for cpu in
            bits(self.numbering.receivers(from, value)).take_while(|cpu| *cpu < self.cpus.len())
        {
            kicks |= self.change(Id::Private { cpu, intid }, |state| {
                if group1 || state.group() == 0 {
                    state.with(LATCH, true)
                } else {
                    state
                }
            });
        }
        kicks
    }
}

fn field(value: u64, at: u32, bits: u32) -> u32 {
    (value >> at) as u32 & ((1 << bits) - 1)
}

/// The name of a system register that is not here, or not in this direction.
fn refused_register(number: u16) -> Refused {
    let (register, why) = match number {
        IAR0 => ("ICC_IAR0_EL1", Why::ReadOnly),
        IAR1 => ("ICC_IAR1_EL1", Why::ReadOnly),
        HPPIR0 => ("ICC_HPPIR0_EL1", Why::ReadOnly),
        HPPIR1 => ("ICC_HPPIR1_EL1", Why::ReadOnly),
        RPR => ("ICC_RPR_EL1", Why::ReadOnly),
        EOIR0 => ("ICC_EOIR0_EL1", Why::WriteOnly),
        EOIR1 => ("ICC_EOIR1_EL1", Why::WriteOnly),
        DIR => ("ICC_DIR_EL1", Why::WriteOnly),
        SGI0R => ("ICC_SGI0R_EL1", Why::WriteOnly),
        SGI1R => ("ICC_SGI1R_EL1", Why::WriteOnly),
        ASGI1R => ("ICC_ASGI1R_EL1", Why::WriteOnly),
        // They would hold more than 5 bits of priority.
        AP0R0..=AP0R3 => ("ICC_AP0R1_EL1 to ICC_AP0R3_EL1", Why::Missing),
        AP1R0..=AP1R3 => ("ICC_AP1R1_EL1 to ICC_AP1R3_EL1", Why::Missing),
        NMIAR1 => ("ICC_NMIAR1_EL1", Why::Missing),
        _ => ("a system register of no CPU interface", Why::Missing),
    };
    Refused { register, why }
}

/// The numbers of the bits that are 1, lowest first.
fn bits(mut word: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        let bit = word.trailing_zeros();
        word &= word.wrapping_sub(1);
        (bit < 64).then_some(bit as usize)
    })
}
