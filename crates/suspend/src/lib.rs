//! The state of an ARM machine as bytes, for a machine that is suspended in one monitor and goes on in another (docs/suspend.md, section 2.5).
//! Only what the architecture knows is in them, never how the monitor keeps it, so they outlive the monitor that wrote them.
//! Memory and devices are the VMM's to save, and it doesn't look into these bytes.
//!
//! **Out**: each vCPU that has stopped writes its registers with [`Image::vcpu`]. The last one to stop, when nothing can change any more,
//! writes the rest with [`Image::machine`]. **In**: [`Saved::check`], then [`Saved::vcpu`] of each vCPU, [`Saved::gic`], and the other
//! parts. Nothing is taken from the bytes that this machine could not have come to by itself: a register is written as the ARM
//! system would, and then has to read as it was.
//!
//! **The form** is words of 64 bits, and [`FORM`] is its number. A change of what is written, or of the order, is a new number:
//! an old state is refused then, as a machine that goes on wrongly is worse than one that starts anew. So is a change of what a guest asks once and
//! that is no word of [`Promises`]: the versions of PSCI and of its call convention, which of their functions there are, and the type and
//! identification registers of the interrupt controller beyond the numbers of vCPUs and SPIs, and what PACGA computes. A monitor with a new form
//! goes on reading those before it that differ only in what is missing at the end, and refuses all others by their number, before the first ARM
//! instruction. In this order:
//!
//! | Words | What |
//! |---|---|
//! | 4 | [`MAGIC`]; the form's number, and the vCPUs from bit 32 on; how many words there are; the sum of all behind it |
//! | [`PROMISES`] | [`Promises`]: what a guest was told about the machine and looks at only once |
//! | 1, 1, 19 | The virtual counter; the groups of `GICD_CTLR`; the AES engine |
//! | [`CPU`] for each vCPU | Its registers, whether it is kicked, and its part of the interrupt controller |
//! | 1 for each SPI | As `gic::Own` has an interrupt |
//! | 1 for each vCPU | [`el1::INTEL_FLAGS`], which form 1 hasn't: it is 0 then, as those monitors had no such register |
//! | 12 for each vCPU | The breakpoints from the third on, and then the watchpoints, which forms 1 and 2 haven't: they are 0 then. Form 2 is written as long as they are |
#![no_std]
#![forbid(unsafe_code)]

mod promises;
mod registers;
#[cfg(test)]
mod tests;

use core::fmt;
use core::ops::Range;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::*};

use a64::SysReg;
use abi::MAX_CPUS;
use el1::psci::{Power, Switch};
use el1::timer;
use el1::{INTEL_FLAGS, Place, SHOWN, Shown};
use gic::Gic;
use state::Vcpu;

pub use promises::{PROMISES, Promises};
use registers::{MORE, REGISTERS};

/// So much memory is set aside for it, whatever machine it is.
const _: () = assert!(words(gic::MAX_CPUS, gic::MAX_SPIS) * 8 <= abi::STATE_LEN as usize);

/// "suspend\0"
pub const MAGIC: u64 = u64::from_le_bytes(*b"suspend\0");
pub const FORM: u32 = 3;
/// The oldest that is read as well.
const OLDEST: u32 = 1;

const HEAD: usize = 4;
const COUNTER: usize = HEAD + PROMISES;
const GROUPS: usize = COUNTER + 1;
const ENGINE: usize = GROUPS + 1;
const ENGINES: usize = 19;
const CPUS: usize = ENGINE + ENGINES;

/// Words of a vCPU. First what it writes itself, and nobody else: whether it is on, X0 to X30, PC, SP_EL0, SP_EL1, PSTATE, FPCR, FPSR, V0 to V31, the three
/// registers for threads, and what `registers.rs` lists.
pub const CPU: usize = OWN + SHARED;
const OWN: usize = 1 + 31 + 6 + 64 + 3 + REGISTERS.len();
const X: usize = 1;
/// FPCR's FIZ, AH and NEP. 0.1.0-beta.6 alone kept what a guest wrote there, though it told its guests that their CPU has no FEAT_AFP.
const ALTERNATE: u64 = 7;
const PC: usize = X + 31;
const V: usize = PC + 6;
const THREADS: usize = V + 64;
const REST: usize = THREADS + 3;
/// Then what others may change while it has stopped already, which the last one to stop writes: its switch, with where it is to start and X0
/// there, whether it is kicked, and its part of the interrupt controller. The switch says whether what it wrote itself counts.
const SHARED: usize = KICKED - OWN + 4 + 32;
const KICKED: usize = OWN + 3;
const INTERRUPTS: usize = KICKED + 4;

/// Whether it is on: a vCPU's first word, and its switch. The last is one that has yet to start.
const OFF: u64 = 0;
const ON: u64 = 1;
const ORDERED: u64 = 2;

/// How many words a machine's state has.
#[must_use]
pub const fn words(cpus: usize, spis: usize) -> usize {
    CPUS + cpus * CPU + spis + at_end(FORM, cpus)
}

/// How many words are behind those that every form has.
const fn at_end(form: u32, cpus: usize) -> usize {
    match form {
        1 => 0,
        2 => cpus,
        _ => cpus * (1 + MORE.len()),
    }
}

const fn of_cpu(number: usize) -> Range<usize> {
    CPUS + number * CPU..CPUS + (number + 1) * CPU
}

/// Which vCPUs have stopped for the last park. Each counts once, however often it says so.
#[derive(Debug)]
pub struct Stopped {
    /// The number of the park for which each one stopped last. Only that vCPU writes it.
    parks: [AtomicU32; MAX_CPUS as usize],
    /// The number of the last park, and in the low half how many vCPUs have stopped for it.
    all: AtomicU64,
}

impl Stopped {
    #[must_use]
    pub const fn new() -> Stopped {
        Stopped {
            parks: [const { AtomicU32::new(0) }; MAX_CPUS as usize],
            all: AtomicU64::new(0),
        }
    }

    /// vCPU `number`, which calls this, has stopped for the park with this number. `true` for one alone: with it all `cpus` have.
    ///
    /// One that is late for a park which is over doesn't count, and one that has said so before doesn't count again.
    pub fn is_last(&self, number: usize, park: u32, cpus: u32) -> bool {
        let is_told = |last: &AtomicU32| last.swap(park, Relaxed) == park;
        if self.parks.get(number).is_none_or(is_told) {
            return false;
        }
        let count = |before| count(before, park);
        let before = self.all.try_update(AcqRel, Acquire, count);
        before.ok().and_then(count) == Some(u64::from(park) << 32 | u64::from(cpus))
    }
}

impl Default for Stopped {
    fn default() -> Stopped {
        Stopped::new()
    }
}

/// What `Stopped::all` is after one more, for the park with this number. `None`: it is one that is late for a park which is over, and doesn't count.
fn count(before: u64, park: u32) -> Option<u64> {
    let last = (before >> 32) as u32;
    if park == last {
        return Some(before + 1);
    }
    // They come round to 1.
    let is_new = park.wrapping_sub(last).cast_signed() > 0;
    is_new.then_some(u64::from(park) << 32 | 1)
}

/// How a vCPU has stopped.
#[derive(Clone, Copy, Debug)]
pub enum Parked<'a> {
    /// It is switched off, or has orders that it hasn't seen.
    Off,
    /// Between two instructions, and goes on at this address. One that sleeps in an instruction goes on behind it: ARM and PSCI allow every such
    /// sleep to end at any time.
    At(&'a Vcpu, u64),
    /// It is to start anew when it wakes.
    Anew { entry: u64, context: u64 },
}

/// Where the state goes.
#[derive(Clone, Copy, Debug)]
pub struct Image<'a> {
    words: &'a [AtomicU64],
    cpus: usize,
}

impl<'a> Image<'a> {
    /// `None`: there are not as many words as [`words`] says.
    #[must_use]
    pub fn new(memory: &'a [AtomicU64], cpus: usize, spis: usize) -> Option<Image<'a>> {
        (memory.len() == words(cpus, spis)).then_some(Image {
            words: memory,
            cpus,
        })
    }

    fn put(&self, at: usize, values: impl IntoIterator<Item = u64>) {
        for (word, value) in self.words[at..].iter().zip(values) {
            word.store(value, Relaxed);
        }
    }

    /// What vCPU `number` has by itself, by that vCPU. It counts together with a [`Image::machine`] behind it.
    pub fn vcpu(&self, number: usize, stopped: Parked<'_>) {
        let at = of_cpu(number).start;
        match stopped {
            Parked::Off => self.start(number, OFF, 0, 0),
            Parked::Anew { entry, context } => self.start(number, ORDERED, entry, context),
            Parked::At(vcpu, pc) => {
                let cpu = &vcpu.cpu;
                let [sp_el0, sp_el1] = el1::stack_pointers(vcpu);
                self.put(at, [ON]);
                self.put(at + X, cpu.x);
                let [fpcr, fpsr] = [cpu.fpcr, cpu.fpsr()].map(u64::from);
                self.put(at + PC, [pc, sp_el0, sp_el1, el1::pstate(vcpu), fpcr, fpsr]);
                self.put(at + V, cpu.v.as_flattened().iter().copied());
                let threads = [
                    cpu.tpidr_el0,
                    vcpu.shown.tpidrro_el0,
                    vcpu.private.tpidr_el1,
                ];
                self.put(at + THREADS, threads);
                self.put(at + REST, REGISTERS.map(|(_, place)| place.get(vcpu)));
                let more = MORE.map(|(_, place)| place.get(vcpu));
                self.at_end(number, Place::IntelFlags.get(vcpu), more);
            }
        }
    }

    /// What vCPU `number` has at the end.
    fn at_end(&self, number: usize, flags: u64, more: [u64; MORE.len()]) {
        let all = self.words.len() - at_end(FORM, self.cpus);
        self.put(all + number, [flags]);
        self.put(all + self.cpus + number * MORE.len(), more);
    }

    /// There is no state: something has changed while [`Image::machine`] would have been at it.
    pub fn spoil(&self) {
        self.put(0, [0]);
    }

    fn start(&self, number: usize, on: u64, entry: u64, context: u64) {
        let at = of_cpu(number).start;
        self.at_end(number, 0, [0; _]);
        self.put(at, core::iter::repeat_n(0, OWN));
        self.put(at, [on, context]);
        self.put(at + PC, [entry]);
    }

    /// Everything else, by the last vCPU to stop. It writes nothing that another vCPU writes: one that is late for a park which the VMM has given up
    /// may be at this while the others stop for the next one already. What it writes then is written again by the last one of that park. `counter` is what the virtual counter reads now, so that nobody has seen a later one.
    pub fn machine(
        &self,
        promises: &Promises,
        counter: u64,
        engine: &aes::State,
        gic: &Gic<'_>,
        vcpus: impl Iterator<Item = (Switch, bool)>,
    ) {
        self.put(HEAD, promises.words());
        self.put(COUNTER, [counter, gic.distributed().into()]);
        self.put(ENGINE, engine_words(engine));
        for (number, (power, is_kicked)) in (0..self.cpus).zip(vcpus) {
            let at = of_cpu(number).start;
            let own = gic.own(number);
            let switch = match power {
                Switch::Off => [OFF, 0, 0],
                Switch::On => [ON, 0, 0],
                Switch::Ordered { entry, context } => [ORDERED, entry, context],
            };
            self.put(at + OWN, switch);
            let head = [
                is_kicked.into(),
                own.active,
                own.control.into(),
                own.on.into(),
            ];
            self.put(at + KICKED, head);
            self.put(at + INTERRUPTS, own.interrupts);
        }
        self.put(of_cpu(self.cpus).start, gic.shared());
        // The form before this one if it says all, which older monitors know as well.
        let more = self.words.len() - self.cpus * MORE.len();
        let is_set = |word: &AtomicU64| word.load(Relaxed) != 0;
        let (form, len) = if self.words[more..].iter().any(is_set) {
            (FORM, self.words.len())
        } else {
            (FORM - 1, more)
        };
        let form = u64::from(form) | (self.cpus as u64) << 32;
        self.put(0, [MAGIC, form, len as u64]);
        let sum = sum(self.words[HEAD..len].iter().map(|word| word.load(Relaxed)));
        self.put(HEAD - 1, [sum]);
    }
}

/// FNV-1a by words. It is against accidents alone.
fn sum(words: impl Iterator<Item = u64>) -> u64 {
    words.fold(0xcbf2_9ce4_8422_2325, |sum, word| {
        (sum ^ word).wrapping_mul(0x100_0000_01b3)
    })
}

fn engine_words(engine: &aes::State) -> [u64; ENGINES] {
    let mut words = [0; ENGINES];
    let has = [engine.passes, engine.key.is_some(), engine.chain.is_some()];
    let has = has
        .iter()
        .rev()
        .fold(0, |all, &on| all << 1 | u64::from(on));
    words[..6].copy_from_slice(&[
        has,
        engine.status.into(),
        engine.mask.into(),
        engine.flag.into(),
        engine.key.unwrap_or(0).into(),
        engine.held as u64,
    ]);
    let chain = engine.chain.unwrap_or_default();
    let rest = engine.given.iter().chain(&chain).chain(&engine.words);
    for (to, &from) in words[6..].iter_mut().zip(rest) {
        *to = from.into();
    }
    words
}

/// Why this machine can't go on from there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It is no state, or not all of one.
    NoState,
    /// The number of its form.
    Form(u32),
    /// The sum is wrong: some of it is not as it was written.
    Sum,
    /// The guest was told something else about the machine.
    Promise {
        what: &'static str,
        was: u64,
        is: u64,
    },
    /// The guest was told that its CPU can do something that this one can't.
    Cpu(el1::Lacks),
    /// A register can't have that value.
    Register {
        cpu: usize,
        register: SysReg,
        value: u64,
    },
    /// The same of PSTATE.
    Pstate {
        cpu: usize,
        value: u64,
    },
    /// It is neither on nor off.
    Power {
        cpu: usize,
    },
    Gic(gic::Illegal),
    Engine,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Refusal::NoState => write!(f, "it is no state of a machine, or not all of one"),
            Refusal::Form(form) => write!(
                f,
                "it has form {form}, and this monitor knows {OLDEST} to {FORM}"
            ),
            Refusal::Sum => write!(f, "some of it is not as it was written"),
            Refusal::Promise { what, was, is } => {
                write!(f, "{what} was {was:#x} there and is {is:#x} here")
            }
            Refusal::Cpu(el1::Lacks {
                register,
                at,
                was,
                is,
            }) => write!(
                f,
                "this CPU can't do as the guest was told: {register} had {was:#x} from bit {at} on there and has {is:#x} here"
            ),
            Refusal::Register {
                cpu,
                register,
                value,
            } => write!(f, "vCPU {cpu} can't have {value:#x} in {register}"),
            Refusal::Pstate { cpu, value } => {
                write!(f, "vCPU {cpu} can't have {value:#x} as its PSTATE")
            }
            Refusal::Power { cpu } => write!(f, "vCPU {cpu} is neither on nor off"),
            Refusal::Gic(illegal) => {
                write!(f, "no interrupt controller can have that: {illegal:?}")
            }
            Refusal::Engine => write!(f, "the AES engine can't be like that"),
        }
    }
}

impl core::error::Error for Refusal {}

/// A state to go on from. The words are a copy that nobody else can change.
#[derive(Clone, Copy, Debug)]
pub struct Saved<'a> {
    words: &'a [u64],
    cpus: usize,
    /// Those that each vCPU has at the end, or none.
    last: &'a [u64],
}

/// A word that is to be shorter than it could be.
fn narrow<T: TryFrom<u64>>(word: u64, else_: Refusal) -> Result<T, Refusal> {
    T::try_from(word).map_err(|_| else_)
}

impl<'a> Saved<'a> {
    /// Whether these are the words of a machine like this one. There may be more behind them.
    pub fn check(words: &'a [u64], promises: &Promises) -> Result<Saved<'a>, Refusal> {
        let [MAGIC, form, len, sum, ..] = *words else {
            return Err(Refusal::NoState);
        };
        let cpus = (form >> 32) as usize;
        let form = form as u32;
        if !(OLDEST..=FORM).contains(&form) {
            return Err(Refusal::Form(form));
        }
        let len: usize = narrow(len, Refusal::NoState)?;
        let words = words.get(..len).ok_or(Refusal::NoState)?;
        let least = cpus.checked_mul(CPU).and_then(|all| all.checked_add(CPUS));
        if least.is_none_or(|least| least > len) {
            return Err(Refusal::NoState);
        }
        if self::sum(words[HEAD..].iter().copied()) != sum {
            return Err(Refusal::Sum);
        }
        promises.hold(&words[HEAD..][..PROMISES])?;
        // The promises have both numbers, so that these are only wrong in a state that was made to deceive.
        let last = at_end(form, cpus);
        let whole = self::words(cpus, promises.spis()) - at_end(FORM, cpus) + last;
        if cpus != promises.cpus() || len != whole {
            return Err(Refusal::NoState);
        }
        let (words, last) = words.split_at(len - last);
        Ok(Saved { words, cpus, last })
    }

    /// The identification registers that the guest knows. The machine that goes on has them as [`el1::Identity::before`].
    #[must_use]
    pub fn shown(&self) -> &'a Shown {
        const AT: usize = COUNTER - SHOWN;
        // It has as many words, as there is a counter behind it.
        self.words[AT..].first_chunk().unwrap_or(&[0; SHOWN])
    }

    /// The virtual counter goes on from this.
    #[must_use]
    pub fn counter(&self) -> u64 {
        self.words[COUNTER]
    }

    fn cpu(&self, number: usize) -> &'a [u64] {
        &self.words[of_cpu(number)]
    }

    /// What vCPU `number` has at the end, and zeros for what its form doesn't have.
    fn at_end(&self, number: usize) -> impl Iterator<Item = ((SysReg, Place), u64)> {
        let registers = [(INTEL_FLAGS, Place::IntelFlags)].into_iter().chain(MORE);
        let more = self.cpus + number * MORE.len();
        let places = [number].into_iter().chain(more..);
        registers.zip(places.map(|at| self.last.get(at).copied().unwrap_or(0)))
    }

    /// Whether vCPU `number` is on, and has orders.
    pub fn power(&self, number: usize) -> Result<Switch, Refusal> {
        let words = self.cpu(number);
        let refusal = Refusal::Power { cpu: number };
        let [switch, entry, context] = words[OWN..KICKED] else {
            return Err(refusal);
        };
        // One that doesn't go on in the middle has nothing of its own but where it is to start, if it sleeps for that.
        let is_empty = |but: &[usize]| {
            self.at_end(number).all(|(_, word)| word == 0)
                && (0..OWN).all(|at| words[at] == 0 || but.contains(&at))
        };
        let ordered = |entry, context| Switch::Ordered { entry, context };
        match (switch, words[0]) {
            (OFF, _) if entry | context == 0 && is_empty(&[]) => Ok(Switch::Off),
            (ORDERED, _) if is_empty(&[]) => Ok(ordered(entry, context)),
            (ON, ON) if entry | context == 0 => Ok(Switch::On),
            (ON, ORDERED) if entry | context == 0 && is_empty(&[0, X, PC]) => {
                Ok(ordered(words[PC], words[X]))
            }
            _ => Err(refusal),
        }
    }

    /// Whether it has a kick that it hasn't had.
    pub fn is_kicked(&self, number: usize) -> Result<bool, Refusal> {
        match self.cpu(number)[KICKED] {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Refusal::Power { cpu: number }),
        }
    }

    /// Gives the vCPU of `machine` the registers it had, if it was on. It has to be new, with the counter going on already. What this does to the
    /// interrupt controller is made good by [`Saved::gic`]. Then the vCPU has to look at its timers.
    pub fn vcpu(&self, vcpu: &mut Vcpu, machine: &el1::Machine<'_>) -> Result<(), Refusal> {
        let (cpu, words) = (machine.number, self.cpu(machine.number));
        if self.power(cpu)? == Switch::On {
            self.registers(words, vcpu, machine)?;
        }
        // As the controller has them, which will be the one that this belongs to.
        let line = |intid: u32| words[INTERRUPTS + intid as usize] & gic::Own::LINE != 0;
        timer::set_lines(vcpu, [timer::VIRTUAL, timer::PHYSICAL].map(line));
        Ok(())
    }

    fn registers(
        &self,
        words: &[u64],
        vcpu: &mut Vcpu,
        machine: &el1::Machine<'_>,
    ) -> Result<(), Refusal> {
        let cpu = machine.number;
        // Nobody is told anything yet.
        let _ = el1::reset(vcpu, machine, words[PC], 0);
        let rest = REGISTERS.into_iter().zip(words[REST..].iter().copied());
        for ((register, place), value) in rest.chain(self.at_end(cpu)) {
            let _ = el1::write(vcpu, machine, register, value);
            if place.get(vcpu) != value {
                return Err(Refusal::Register {
                    cpu,
                    register,
                    value,
                });
            }
        }
        let [_, sp_el0, sp_el1, pstate, fpcr, fpsr] =
            words[PC..V].as_array().copied().ok_or(Refusal::NoState)?;
        el1::set_state(vcpu, pstate, [sp_el0, sp_el1])
            .ok_or(Refusal::Pstate { cpu, value: pstate })?;
        vcpu.cpu.x.copy_from_slice(&words[X..PC]);
        vcpu.cpu
            .v
            .as_flattened_mut()
            .copy_from_slice(&words[V..THREADS]);
        let fpcr = fpcr & !ALTERNATE;
        vcpu.cpu.set_fpcr(fpcr as u32);
        vcpu.cpu.set_fpsr(fpsr as u32);
        for (register, value, is) in [
            (SysReg::FPCR, fpcr, vcpu.cpu.fpcr),
            (SysReg::FPSR, fpsr, vcpu.cpu.fpsr()),
        ] {
            if value != u64::from(is) {
                return Err(Refusal::Register {
                    cpu,
                    register,
                    value,
                });
            }
        }
        vcpu.cpu.tpidr_el0 = words[THREADS];
        vcpu.shown.tpidrro_el0 = words[THREADS + 1];
        vcpu.private.tpidr_el1 = words[THREADS + 2];
        Ok(())
    }

    /// Makes the interrupt controller the one that was saved, behind [`Saved::vcpu`] of each vCPU. `room` is for one of them each.
    pub fn gic(&self, gic: &Gic<'_>, room: &mut [gic::Own]) -> Result<(), Refusal> {
        for (number, own) in room.iter_mut().enumerate().take(self.cpus) {
            let words = &self.cpu(number)[KICKED + 1..];
            let illegal = Refusal::Gic(gic::Illegal::Interface(number));
            *own = gic::Own {
                active: words[0],
                control: narrow(words[1], illegal)?,
                on: narrow(words[2], illegal)?,
                interrupts: words[3..].as_array().copied().ok_or(illegal)?,
            };
        }
        let groups = narrow(self.words[GROUPS], Refusal::Gic(gic::Illegal::Groups))?;
        gic.load(groups, room, &self.words[of_cpu(self.cpus).start..])
            .map_err(Refusal::Gic)
    }

    /// The AES engine, which its own `set_state` has to find possible as well.
    pub fn engine(&self) -> Result<aes::State, Refusal> {
        let mut short = [0; ENGINES];
        for (to, &from) in short.iter_mut().zip(&self.words[ENGINE..]) {
            *to = narrow(from, Refusal::Engine)?;
        }
        let [
            has,
            status,
            mask,
            flag,
            key,
            held,
            a,
            b,
            c,
            d,
            e,
            f,
            g,
            h,
            words @ ..,
        ] = short;
        let has = |bit: u32| has >> bit & 1 != 0;
        let state = aes::State {
            passes: has(0),
            status,
            mask,
            flag,
            key: has(1).then_some(key),
            given: [a, b, c, d],
            chain: has(2).then_some([e, f, g, h]),
            words,
            held: held as usize,
        };
        // So that nothing is left out without a word.
        let same = engine_words(&state) == self.words[ENGINE..CPUS];
        same.then_some(state).ok_or(Refusal::Engine)
    }
}

/// Of all vCPUs, for [`Image::machine`].
pub fn switches<'a>(
    power: &'a [Power],
    is_kicked: impl Fn(usize) -> bool + 'a,
) -> impl Iterator<Item = (Switch, bool)> + 'a {
    (0..)
        .zip(power)
        .map(move |(number, power)| (power.get(), is_kicked(number)))
}
