//! Machines whose vCPUs, interrupts and engine have been written to at random, out and in again: nothing is missing, and what is wrong is refused.
extern crate std;

use core::mem::discriminant;
use std::boxed::Box;
use std::collections::HashSet;
use std::string::ToString;
use std::vec::Vec;

use a64::SysReg;
use abi::{Boot, Span};
use el1::{Absent, Identity, Machine, Place, identity};
use gic::{Frame, Gic, Own, REDISTRIBUTOR_SIZE};
use state::Vcpu;

use super::*;

const CPUS_HERE: usize = 3;
const SPIS_HERE: usize = 96;
const NOW: u64 = 1 << 40;
const KEY: [u8; 32] = [7; 32];

/// xorshift64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }

    /// Numbers with few bits and with many.
    fn value(&mut self) -> u64 {
        match self.below(4) {
            0 => self.next() & self.next() & self.next(),
            1 => self.next() | self.next(),
            2 => 1 << self.below(64),
            _ => self.next(),
        }
    }
}

fn identity() -> Identity {
    Identity {
        pa_bits: 40,
        wide: false,
        counter_hz: 24_000_000,
        midr: identity::MIDR,
        code_line: 64,
        absent: Absent::default(),
        numbering: gic::Numbering::By16,
        before: None,
    }
}

fn boot() -> Boot {
    Boot {
        cpus: CPUS_HERE as u32,
        ram: Span {
            at: 1 << 32,
            len: 1 << 30,
        },
        gicd: 0x1000_0000,
        gicr: 0x1001_0000,
        ..Boot::default()
    }
}

fn promises(identity: &Identity) -> Promises {
    Promises::new(&boot(), SPIS_HERE, identity)
}

struct Whole {
    identity: Identity,
    gic: Gic<'static>,
    vcpus: Vec<Box<Vcpu>>,
    power: Vec<Power>,
    kicked: Vec<bool>,
    engine: aes::Engine,
    counter: u64,
}

fn engine() -> aes::Engine {
    aes::Engine::new([Some(aes::Key::new(1, &KEY)), None, None, None])
}

impl Whole {
    fn new() -> Whole {
        let cpus: Vec<gic::Cpu> = (0..CPUS_HERE).map(|_| gic::Cpu::new()).collect();
        let spis: Vec<gic::Spi> = (0..SPIS_HERE).map(|_| gic::Spi::new()).collect();
        Whole {
            identity: identity(),
            gic: Gic::new(cpus.leak(), spis.leak()).unwrap(),
            vcpus: (0..CPUS_HERE).map(|_| Box::new(Vcpu::RESET)).collect(),
            power: (0..CPUS_HERE).map(|_| Power::new(false)).collect(),
            kicked: std::vec![false; CPUS_HERE],
            engine: engine(),
            counter: NOW,
        }
    }

    fn random(random: &mut Random) -> Whole {
        let mut whole = Whole::new();
        for number in 0..CPUS_HERE {
            whole.power[number].set(match random.below(4) {
                0 => Switch::Off,
                1 => Switch::Ordered {
                    entry: random.next(),
                    context: random.next(),
                },
                _ => Switch::On,
            });
            whole.kicked[number] = random.below(2) != 0;
            let machine = Machine {
                identity: &identity(),
                gic: &whole.gic,
                number,
                now: NOW,
            };
            let vcpu = &mut *whole.vcpus[number];
            let _ = el1::reset(vcpu, &machine, random.next(), 0);
            // All registers there are, whatever comes of it.
            let first = random.next() as u16;
            for at in 0..=0x7fff {
                let register = SysReg(0x8000 | first.wrapping_add(at));
                let _ = el1::write(vcpu, &machine, register, random.value());
            }
            for x in &mut vcpu.cpu.x {
                *x = random.next();
            }
            for v in vcpu.cpu.v.as_flattened_mut() {
                *v = random.next();
            }
            let level = [0, 4, 5][random.below(3) as usize];
            let bits = random.next() & 0xf1c0_13c0 & !(1 << 20);
            let stacks = [random.next(), random.next()];
            el1::set_state(vcpu, level | bits, stacks).unwrap();
            assert_eq!(el1::pstate(vcpu), level | bits);
            assert_eq!(el1::stack_pointers(vcpu), stacks);
        }
        for _ in 0..4000 {
            let value = random.value();
            let _ = if random.below(3) == 0 {
                let at = random.below(0x6800) as u32 & !3;
                whole.gic.write(Frame::Distributor, at, 4, value)
            } else {
                let at = random.below(u64::from(REDISTRIBUTOR_SIZE) * 3) as u32 & !3;
                whole.gic.write(Frame::Redistributors, at, 4, value)
            };
        }
        // Every other one lets interrupts through, or there would hardly ever be one to be told of.
        if random.below(2) == 0 {
            let _ = whole.gic.write(Frame::Distributor, 0, 4, 3);
            for number in 0..CPUS_HERE {
                for (register, value) in [
                    (SysReg::ICC_PMR_EL1, 0xff),
                    (SysReg::ICC_AP0R0_EL1, 0),
                    (SysReg::ICC_AP1R0_EL1, 0),
                    (SysReg::ICC_IGRPEN0_EL1, 1),
                    (SysReg::ICC_IGRPEN1_EL1, 1),
                ] {
                    let _ = whole.gic.write_register(number, register.0, value);
                }
            }
        }
        for word in 0..2 {
            let [level, raised] = [random.next(), random.next()].map(AtomicU64::new);
            let _ = whole.gic.move_lines(word, &level, &raised);
        }
        for number in 0..CPUS_HERE {
            let _ = whole.gic.set_ppi(number, 20, random.below(2) != 0);
        }
        whole.engine_at_work(random);
        whole
    }

    /// Up to some word of its queue.
    fn engine_at_work(&mut self, random: &mut Random) {
        let given = [0x1011_0000, 5, 6, 7, 8];
        for &word in given.iter().take(random.below(2) as usize * 5) {
            let _ = self.engine.write(0x200, 4, word, |_, _| true);
        }
        let words = [
            // The machine's, or none.
            [0x1191_0000, 0x8000_0100][random.below(2) as usize],
            0x2000_0000,
            1,
            2,
            3,
            4,
            0x8800_0123,
            0x5000_0010,
            0,
            0x1000,
        ];
        let engine = &mut self.engine;
        let _ = engine.write(0x1c, 4, random.next() as u32, |_, _| true);
        for &word in words.iter().take(random.below(12) as usize) {
            let _ = engine.write(0x200, 4, word, |_, _| true);
        }
        if random.below(8) == 0 {
            let _ = engine.hand_over();
        }
        let _ = engine.job();
    }

    fn save(&self) -> Vec<u64> {
        let memory: Vec<AtomicU64> = (0..words(CPUS_HERE, SPIS_HERE))
            .map(|_| AtomicU64::new(0xdead))
            .collect();
        let image = Image::new(&memory, CPUS_HERE, SPIS_HERE).unwrap();
        for (number, vcpu) in self.vcpus.iter().enumerate() {
            image.vcpu(
                number,
                match self.power[number].get() {
                    Switch::On => Parked::At(vcpu, vcpu.cpu.pc),
                    _ => Parked::Off,
                },
            );
        }
        let vcpus = switches(&self.power, |number| self.kicked[number]);
        let engine = self.engine.state().unwrap();
        image.machine(
            &promises(&self.identity),
            self.counter,
            &engine,
            &self.gic,
            vcpus,
        );
        let mut words: Vec<u64> = memory.into_iter().map(AtomicU64::into_inner).collect();
        words.truncate(words[2] as usize);
        words
    }

    fn load(words: &[u64]) -> Result<Whole, Refusal> {
        let mut whole = Whole::new();
        let saved = Saved::check(words, &promises(&whole.identity))?;
        whole.identity.before = Some(Box::leak(Box::new(*saved.shown())));
        whole.counter = saved.counter();
        for number in 0..CPUS_HERE {
            let machine = Machine {
                identity: &whole.identity,
                gic: &whole.gic,
                number,
                now: saved.counter(),
            };
            saved.vcpu(&mut whole.vcpus[number], &machine)?;
            whole.power[number].set(saved.power(number)?);
            whole.kicked[number] = saved.is_kicked(number)?;
        }
        saved.gic(&whole.gic, &mut [Own::default(); CPUS_HERE])?;
        if !whole.engine.set_state(&saved.engine()?) {
            return Err(Refusal::Engine);
        }
        Ok(whole)
    }
}

fn sealed(mut words: Vec<u64>) -> Vec<u64> {
    words[HEAD - 1] = sum(words[HEAD..].iter().copied());
    words
}

/// Everything of `private.regs` that means something.
fn kept(vcpu: &Vcpu) -> Vec<u64> {
    let mut regs = vcpu.private.regs.to_vec();
    // Where the next look at the timers is, and the stack pointer in use, which is elsewhere.
    regs[Place::TimerFrom as usize] = 0;
    let own = el1::pstate(vcpu) & 5 == 5;
    regs[if own { Place::SpEl1 } else { Place::SpEl0 } as usize] = 0;
    regs
}

#[test]
fn what_goes_out_comes_in_whole() {
    let mut random = Random(0x1234_5678_9abc_def1);
    let (mut on, mut told) = (0, 0);
    for _ in 0..60 {
        let before = Whole::random(&mut random);
        let words = before.save();
        let after = Whole::load(&words).unwrap();
        assert_eq!(after.save(), words);
        assert_eq!(after.counter, before.counter);
        assert_eq!(after.engine.state(), before.engine.state());
        for number in 0..CPUS_HERE {
            let switch = |whole: &Whole| (whole.power[number].get(), whole.kicked[number]);
            assert_eq!(switch(&before), switch(&after));
            let [a, b] = [&before, &after].map(|whole| &*whole.vcpus[number]);
            if before.power[number].get() == Switch::On {
                on += 1;
                assert_eq!(kept(a), kept(b));
                assert_eq!(a.private.ctx, b.private.ctx);
                assert_eq!((a.cpu.sp, a.cpu.dit), (b.cpu.sp, b.cpu.dit));
                // As it is and not as `save` tells it, which could leave out the same twice.
                assert_eq!((a.cpu.pc, a.cpu.x), (b.cpu.pc, b.cpu.x));
                assert_eq!(a.cpu.v, b.cpu.v);
                assert_eq!(el1::pstate(a), el1::pstate(b));
                let floats = |vcpu: &Vcpu| (vcpu.cpu.fpcr, vcpu.cpu.fpsr());
                assert_eq!(floats(a), floats(b));
                let threads = |vcpu: &Vcpu| {
                    (
                        vcpu.cpu.tpidr_el0,
                        vcpu.shown.tpidrro_el0,
                        vcpu.private.tpidr_el1,
                    )
                };
                assert_eq!(threads(a), threads(b));
            }
            let lines = |vcpu: &Vcpu| Place::TimerLines.get(vcpu);
            assert_eq!(lines(a), lines(b));
            // What the controllers say from now on, and give out.
            for _ in 0..20 {
                let signal = before.gic.signal(number);
                assert_eq!(signal, after.gic.signal(number));
                told += u32::from(signal.is_some());
                for register in [SysReg::ICC_IAR1_EL1, SysReg::ICC_IAR0_EL1] {
                    let [a, b] =
                        [&before, &after].map(|whole| whole.gic.read_register(number, register.0));
                    assert_eq!(a, b);
                }
            }
        }
        // Its lines too: the same levels again change nothing.
        let words = after.save();
        for word in 0..2 {
            let shared: Vec<u64> = after.gic.shared().collect();
            let level = (0..64).fold(0, |all, bit| {
                let word = shared.get(64 * word + bit).copied().unwrap_or(0);
                all | u64::from(word & Own::LINE != 0) << bit
            });
            let _ = after
                .gic
                .move_lines(word, &AtomicU64::new(level), &AtomicU64::new(0));
        }
        assert_eq!(after.save(), words);
        // A line that fell while nobody was there to see it is down in both.
        let after = Whole::load(&words).unwrap();
        for word in 0..2 {
            let level = random.next() & random.next();
            for whole in [&before, &after] {
                let level = AtomicU64::new(level);
                let _ = whole.gic.move_lines(word, &level, &AtomicU64::new(0));
            }
        }
        assert!(before.gic.shared().eq(after.gic.shared()));
    }
    assert!(on > 50 && told > 100, "{on} {told}");
}

#[test]
fn a_word_that_is_wrong_is_refused_or_taken_as_it_is() {
    let mut random = Random(0xfeed_beef_1234_5679);
    let (mut refused, mut taken) = (0, 0);
    let (mut kinds, mut promises) = (Vec::new(), Vec::new());
    for _ in 0..20 {
        let words = Whole::random(&mut random).save();
        for at in 0..words.len() {
            let mut wrong = words.clone();
            wrong[at] ^= random.value().max(1);
            let Err(refusal) = Whole::load(&wrong) else {
                panic!("word {at} is not in the sum");
            };
            kinds.push(discriminant(&refusal));
            let wrong = sealed(wrong);
            match Whole::load(&wrong) {
                Err(refusal) => {
                    refused += 1;
                    assert!(!refusal.to_string().is_empty());
                    kinds.push(discriminant(&refusal));
                    if let Refusal::Promise { what, .. } = refusal {
                        promises.push(what);
                    }
                }
                Ok(whole) => {
                    taken += 1;
                    let now = whole.save();
                    let lost = |&at: &usize| at != HEAD - 1 && now[at] != wrong[at];
                    let lost = (0..words.len()).find(lost);
                    assert_eq!(lost, None, "word {at} was changed without a word");
                }
            }
        }
    }
    assert!(refused > 5000 && taken > 1000, "{refused} {taken}");
    // Every reason that there is, and every number that has to be the same.
    let kinds: HashSet<_> = kinds.into_iter().collect();
    let promises: HashSet<_> = promises.into_iter().collect();
    assert_eq!((kinds.len(), promises.len()), (10, 16));
}

#[test]
fn what_is_cut_short_or_of_another_machine_is_refused_by_name() {
    let words = Whole::random(&mut Random(99)).save();
    for len in [0, 1, HEAD, HEAD + 5, CPUS, words.len() - 1] {
        assert_eq!(Whole::load(&words[..len]).err(), Some(Refusal::NoState));
    }
    let mut more = words.clone();
    more.resize(more.len() + 100, 5);
    assert!(Whole::load(&more).is_ok());
    // One that was made to deceive: its sum is right.
    for (at, by) in [(1, 1 << 32), (2, 1)] {
        let mut wrong = words.clone();
        wrong[at] -= by;
        let len = wrong[2] as usize;
        wrong[HEAD - 1] = sum(wrong[HEAD..len].iter().copied());
        assert_eq!(Whole::load(&wrong).err(), Some(Refusal::NoState));
    }
    let mut lines = words.clone();
    lines[of_cpu(CPUS_HERE).start + 7] |= 1 << 63;
    let interrupt = gic::Illegal::Interrupt(32 + 7);
    assert_eq!(
        Whole::load(&sealed(lines)).err(),
        Some(Refusal::Gic(interrupt))
    );
    let mut form = words.clone();
    form[1] = u64::from(FORM + 1) | (CPUS_HERE as u64) << 32;
    assert_eq!(Whole::load(&form).err(), Some(Refusal::Form(FORM + 1)));

    let refusal = |boot: &Boot, identity: &Identity| {
        let promises = Promises::new(boot, SPIS_HERE, identity);
        Saved::check(&words, &promises).unwrap_err().to_string()
    };
    let mut other = boot();
    other.ram.len = 2 << 30;
    assert_eq!(
        refusal(&other, &identity()),
        "the RAM's size was 0x40000000 there and is 0x80000000 here"
    );
    // One from an older monitor says 0 for where the engine is. What says something else has to be right.
    let mut with_engine = boot();
    (with_engine.engine.at, with_engine.engine.spi) = (0x1200_0000, 18);
    let here = Promises::new(&with_engine, SPIS_HERE, &identity());
    assert!(Saved::check(&words, &here).is_ok());
    let mut elsewhere = words.clone();
    elsewhere[HEAD + 10] = 0x1300_0000;
    assert_eq!(
        Saved::check(&sealed(elsewhere), &here)
            .unwrap_err()
            .to_string(),
        "the address of the AES engine was 0x13000000 there and is 0x12000000 here"
    );
    let absent = Absent {
        cryptography: true,
        ..Absent::default()
    };
    let other = Identity {
        absent,
        ..identity()
    };
    assert_eq!(
        refusal(&boot(), &other),
        "this CPU can't do as the guest was told: ID_AA64ISAR0_EL1 had 0x2 from bit 4 on there and has 0x0 here"
    );
}

/// What a monitor wrote that had two breakpoints and two watchpoints, which is what this one writes while no others are set; and one that didn't
/// have the register for Intel programs either.
#[test]
fn a_state_of_a_form_before_goes_on() {
    let mut before = Whole::random(&mut Random(5));
    let form = |words: &[u64]| words[1] as u32;
    assert_eq!(form(&before.save()), FORM);
    for vcpu in &mut before.vcpus {
        for (_, place) in MORE {
            vcpu.private.regs[place as usize] = 0;
        }
    }
    let words = before.save();
    assert_eq!(form(&words), 2);
    assert_eq!(Whole::load(&words).unwrap().save(), words);
    for vcpu in &mut before.vcpus {
        vcpu.private.regs[Place::IntelFlags as usize] = 0;
    }
    let words = before.save();
    let mut old = words.clone();
    old.truncate(words.len() - CPUS_HERE);
    old[1] = 1 | (CPUS_HERE as u64) << 32;
    old[2] = old.len() as u64;
    let mut old = sealed(old);
    assert_eq!(Whole::load(&old).unwrap().save(), words);
    // Each form has its own length.
    old[1] += 1;
    assert_eq!(Whole::load(&old).err(), Some(Refusal::NoState));
}

#[test]
fn bits_that_an_older_monitor_let_stay_in_fpcr_go() {
    let words = Whole::random(&mut Random(6)).save();
    let mut old = words.clone();
    // One that is off has no registers.
    let on = (0..CPUS_HERE).map(|number| of_cpu(number).start);
    let on: Vec<usize> = on.filter(|&at| words[at] != 0).collect();
    for at in &on {
        old[at + PC + 4] |= 7;
    }
    assert_eq!(Whole::load(&sealed(old.clone())).unwrap().save(), words);
    // Others were never there.
    old[on[0] + PC + 4] |= 1 << 3;
    let refusal = Whole::load(&sealed(old)).err();
    assert!(matches!(refusal, Some(Refusal::Register { .. })));
}

#[test]
fn a_guest_goes_on_beside_new_features_and_never_hears_of_them() {
    let mut old = Whole::random(&mut Random(7));
    old.identity.absent.cryptography = true;
    old.identity.absent.pan = true;
    let words = old.save();
    let mut machine = Whole::load(&words).unwrap();
    // As often as it likes.
    for _ in 0..2 {
        assert_eq!(machine.identity.shown(), old.identity.shown());
        assert_ne!(machine.identity.shown(), identity().shown());
        assert_eq!(machine.save(), words);
        machine = Whole::load(&words).unwrap();
    }
}

#[test]
fn a_wide_machine_begins_as_any_other_again_and_its_guest_hears_nothing_new() {
    let mut old = Whole::random(&mut Random(9));
    old.identity.wide = true;
    let words = old.save();
    let machine = Whole::load(&words).unwrap();
    assert!(!machine.identity.wide);
    assert_eq!(machine.identity.shown(), old.identity.shown());
    assert_eq!(machine.save(), words);
}

#[test]
fn one_that_sleeps_to_start_anew_has_orders() {
    let whole = Whole::new();
    whole.power[0].set(Switch::On);
    let memory: Vec<AtomicU64> = (0..words(CPUS_HERE, SPIS_HERE))
        .map(|_| AtomicU64::new(0))
        .collect();
    let image = Image::new(&memory, CPUS_HERE, SPIS_HERE).unwrap();
    let (entry, context) = (0x4000, 9);
    image.vcpu(0, Parked::Anew { entry, context });
    image.vcpu(1, Parked::Off);
    image.vcpu(2, Parked::Off);
    let engine = whole.engine.state().unwrap();
    let vcpus = switches(&whole.power, |_| false);
    image.machine(&promises(&whole.identity), NOW, &engine, &whole.gic, vcpus);
    let words: Vec<u64> = memory.into_iter().map(AtomicU64::into_inner).collect();
    let after = Whole::load(&words).unwrap();
    assert_eq!(after.power[0].get(), Switch::Ordered { entry, context });
    assert_eq!(after.power[1].get(), Switch::Off);
}

/// The last vCPU to stop for one park is still at it when another one, which it saw with orders, has taken them and stopped for the next.
#[test]
fn one_that_is_late_leaves_what_others_wrote() {
    let mut whole = Whole::random(&mut Random(5));
    let words_of = |whole: &Whole, image: &Image<'_>, power: [Switch; CPUS_HERE]| {
        let engine = whole.engine.state().unwrap();
        let vcpus = power.into_iter().zip(whole.kicked.iter().copied());
        image.machine(&promises(&whole.identity), NOW, &engine, &whole.gic, vcpus);
    };
    let memory: Vec<AtomicU64> = (0..words(CPUS_HERE, SPIS_HERE))
        .map(|_| AtomicU64::new(0))
        .collect();
    let image = Image::new(&memory, CPUS_HERE, SPIS_HERE).unwrap();
    let machine = Machine {
        identity: &identity(),
        gic: &whole.gic,
        number: 1,
        now: NOW,
    };
    let _ = el1::reset(&mut whole.vcpus[1], &machine, 0x8000, 6);
    image.vcpu(0, Parked::Off);
    image.vcpu(1, Parked::At(&whole.vcpus[1], 0x8004));
    image.vcpu(2, Parked::Off);
    let ordered = Switch::Ordered {
        entry: 0x8000,
        context: 6,
    };
    words_of(&whole, &image, [Switch::Off, ordered, Switch::Off]);
    words_of(&whole, &image, [Switch::Off, Switch::On, Switch::Off]);
    let saved: Vec<u64> = memory.iter().map(|word| word.load(Relaxed)).collect();
    let after = Whole::load(&saved).unwrap();
    assert_eq!(after.power[1].get(), Switch::On);
    assert_eq!(
        (after.vcpus[1].cpu.pc, after.vcpus[1].cpu.x[0]),
        (0x8004, 6)
    );
    image.spoil();
    let spoilt: Vec<u64> = memory.into_iter().map(AtomicU64::into_inner).collect();
    assert_eq!(Whole::load(&spoilt).err(), Some(Refusal::NoState));
}

/// Without that the state would be summed up while a vCPU still writes its part, and nobody could go on from it.
#[test]
fn one_that_stops_twice_for_a_park_is_not_taken_for_another() {
    let stopped = Stopped::new();
    for park in 1..4 {
        assert!(!stopped.is_last(0, park, 3));
        assert!(!stopped.is_last(1, park, 3));
        assert!(!stopped.is_last(1, park, 3), "vCPU 2 still runs");
        assert!(!stopped.is_last(0, park, 3));
        assert!(stopped.is_last(2, park, 3));
        // Nor does the last one do its work twice.
        assert!(!stopped.is_last(2, park, 3));
        assert!(!stopped.is_last(1, park, 3));
    }
    // Who is late for one park still counts for the next.
    assert!(!stopped.is_last(0, 5, 2));
    assert!(!stopped.is_last(1, 4, 2));
    assert!(stopped.is_last(1, 5, 2));
}

#[test]
fn each_park_counts_its_own_vcpus() {
    let mut seen = 0;
    for park in [1, 2, 3, u32::MAX, 1] {
        for cpu in 1..=64 {
            // One that has slept through the last one, if there was one.
            let late = if park == 1 { u32::MAX } else { park - 1 };
            assert_eq!(
                count(seen, late).filter(|_| seen >> 32 == u64::from(park)),
                None
            );
            seen = count(seen, park).unwrap();
            assert_eq!(seen, u64::from(park) << 32 | cpu);
        }
        // They come round.
        if park == 3 {
            seen = u64::from(u32::MAX - 1) << 32 | 64;
        }
    }
}
