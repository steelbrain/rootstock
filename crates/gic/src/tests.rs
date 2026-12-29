//! What systems rely on, one by one, and long random runs against the plain model.

use core::sync::atomic::Ordering::SeqCst;
use std::vec::Vec;

use crate::atomic::AtomicU64;
use crate::model::{Model, Op};
use crate::{
    BadSize, Cpu, Frame, Gic, Kicks, Numbering, REDISTRIBUTOR_SIZE, Refused, Signal, Spi, Why,
};

pub(crate) const DIST: Frame = Frame::Distributor;
pub(crate) const REDIST: Frame = Frame::Redistributors;

pub(crate) const PMR: [u16; 4] = [0, 4, 6, 0];
pub(crate) const IAR1: [u16; 4] = [0, 12, 12, 0];
pub(crate) const EOIR1: [u16; 4] = [0, 12, 12, 1];
pub(crate) const HPPIR1: [u16; 4] = [0, 12, 12, 2];
pub(crate) const BPR1: [u16; 4] = [0, 12, 12, 3];
pub(crate) const CTLR: [u16; 4] = [0, 12, 12, 4];
pub(crate) const IGRPEN0: [u16; 4] = [0, 12, 12, 6];
pub(crate) const IGRPEN1: [u16; 4] = [0, 12, 12, 7];
pub(crate) const IAR0: [u16; 4] = [0, 12, 8, 0];
pub(crate) const EOIR0: [u16; 4] = [0, 12, 8, 1];
pub(crate) const BPR0: [u16; 4] = [0, 12, 8, 3];
pub(crate) const AP0R0: [u16; 4] = [0, 12, 8, 4];
pub(crate) const AP1R0: [u16; 4] = [0, 12, 9, 0];
pub(crate) const DIR: [u16; 4] = [0, 12, 11, 1];
pub(crate) const RPR: [u16; 4] = [0, 12, 11, 3];
pub(crate) const SGI1R: [u16; 4] = [0, 12, 11, 5];
pub(crate) const ASGI1R: [u16; 4] = [0, 12, 11, 6];
pub(crate) const SGI0R: [u16; 4] = [0, 12, 11, 7];

/// The interrupts most of the random tests are about: few enough that they meet.
pub(crate) const FEW: [u32; 7] = [1, 2, 27, 30, 33, 40, 95];

/// `MRS`'s number of a register: bits 20 to 5 of the instruction.
fn number([op1, crn, crm, op2]: [u16; 4]) -> u16 {
    0b11 << 14 | op1 << 11 | crn << 7 | crm << 3 | op2
}

pub(crate) fn memory(cpus: usize, spis: usize) -> (Vec<Cpu>, Vec<Spi>) {
    let cpus = (0..cpus).map(|_| Cpu::new()).collect();
    (cpus, (0..spis).map(|_| Spi::new()).collect())
}

impl Gic<'_> {
    /// Does it, and says what was read and who is to be kicked.
    pub(crate) fn apply(&self, op: Op) -> Result<(u64, Kicks), Refused> {
        Ok(match op {
            Op::Read(frame, offset, size) => (self.read(frame, offset, size)?, Kicks::NONE),
            Op::Write(frame, offset, size, value) => (0, self.write(frame, offset, size, value)?),
            Op::Mrs(cpu, register) => (self.read_register(cpu, number(register))?, Kicks::NONE),
            Op::Msr(cpu, register, value) => {
                (0, self.write_register(cpu, number(register), value)?)
            }
            Op::Ppi(cpu, intid, high) => (0, self.set_ppi(cpu, intid, high)),
            Op::Lines(word, level, raised) => {
                let [level, raised] = [level, raised].map(AtomicU64::new);
                (0, self.move_lines(word, &level, &raised))
            }
            Op::ResetInterface(cpu) => (0, self.reset_interface(cpu)),
        })
    }

    pub(crate) fn mrs(&self, cpu: usize, register: [u16; 4]) -> u64 {
        self.apply(Op::Mrs(cpu, register)).unwrap().0
    }

    pub(crate) fn msr(&self, cpu: usize, register: [u16; 4], value: u64) -> Kicks {
        self.apply(Op::Msr(cpu, register, value)).unwrap().1
    }

    pub(crate) fn poke(&self, frame: Frame, offset: u32, value: u64) -> Kicks {
        self.write(frame, offset, 4, value).unwrap()
    }

    /// What a vCPU does that takes an IRQ, until it unmasks interrupts and nothing more urgent waits.
    fn take(&self, cpu: usize, intid: u64) {
        assert_eq!(self.signal(cpu), Some(Signal::Irq));
        assert_eq!(self.mrs(cpu, IAR1), intid);
        assert_eq!(self.signal(cpu), None);
    }

    fn line(&self, intid: u32, high: bool) -> Kicks {
        let bit = 1 << (intid - 32);
        let level = if high { bit } else { 0 };
        self.apply(Op::Lines(0, level, level)).unwrap().1
    }

    /// As a system leaves it that has started: everything in group 1, on, at priority 0xa0, awake,
    /// and nothing masked.
    pub(crate) fn start(&self) {
        let words = self.intids() / 32;
        let mut kicks = Kicks::NONE;
        for word in 1..words {
            kicks |= self.poke(DIST, 0x80 + 4 * word, u64::MAX);
            kicks |= self.poke(DIST, 0x100 + 4 * word, u64::MAX);
            for n in 0..8 {
                kicks |= self.poke(DIST, 0x400 + 32 * word + 4 * n, 0xa0a0_a0a0);
            }
        }
        for cpu in 0..self.cpus.len() {
            let base = REDISTRIBUTOR_SIZE * cpu as u32;
            kicks |= self.poke(REDIST, base + 0x14, 0);
            kicks |= self.poke(REDIST, base + 0x1_0080, u64::MAX);
            kicks |= self.poke(REDIST, base + 0x1_0100, u64::MAX);
            for n in 0..8 {
                kicks |= self.poke(REDIST, base + 0x1_0400 + 4 * n, 0xa0a0_a0a0);
            }
            kicks |= self.msr(cpu, PMR, 0xf0);
            kicks |= self.msr(cpu, IGRPEN1, 1);
        }
        kicks |= self.poke(DIST, 0, 2);
        assert_eq!(kicks, Kicks::NONE, "nothing is pending yet");
    }
}

/// A controller with 2 vCPUs and 64 SPIs, started.
macro_rules! started {
    ($gic:ident) => {
        let (cpus, spis) = memory(2, 64);
        let $gic = Gic::new(&cpus, &spis).unwrap();
        $gic.start();
    };
}

const CPU0: Kicks = Kicks(1);
const CPU1: Kicks = Kicks(2);

#[test]
fn a_level_interrupt_still_high_after_its_end_is_taken_again() {
    started!(gic);
    assert_eq!(gic.line(40, true), CPU0);
    gic.take(0, 40);
    assert_eq!(gic.msr(0, EOIR1, 40), CPU0);
    gic.take(0, 40);
    assert_eq!(gic.line(40, false), Kicks::NONE);
    assert_eq!(gic.msr(0, EOIR1, 40), Kicks::NONE);
    assert_eq!(gic.mrs(0, IAR1), 1023);
}

#[test]
fn a_timer_interrupt_ends_when_its_line_goes_down() {
    started!(gic);
    assert_eq!(gic.set_ppi(1, 27, true), CPU1);
    assert_eq!(gic.mrs(0, IAR1), 1023, "it is the other vCPU's");
    assert_eq!(gic.mrs(1, IAR1), 27);
    assert_eq!(gic.set_ppi(1, 27, false), Kicks::NONE);
    assert_eq!(gic.msr(1, EOIR1, 27), Kicks::NONE);
    assert_eq!(gic.signal(1), None);
}

#[test]
fn an_sgi_sent_twice_before_the_acknowledge_is_one() {
    started!(gic);
    let sgi = 5 << 24 | 0b10;
    assert_eq!(gic.msr(0, SGI1R, sgi), CPU1);
    assert_eq!(gic.msr(0, SGI1R, sgi), Kicks::NONE);
    assert_eq!(gic.mrs(1, IAR1), 5);
    assert_eq!(gic.msr(1, EOIR1, 5), Kicks::NONE);
    assert_eq!(gic.mrs(1, IAR1), 1023);
}

#[test]
fn an_sgi_sent_again_while_it_is_handled_is_taken_again() {
    started!(gic);
    let sgi = 5 << 24 | 0b10;
    assert_eq!(gic.msr(0, SGI1R, sgi), CPU1);
    gic.take(1, 5);
    assert_eq!(gic.msr(0, SGI1R, sgi), Kicks::NONE, "it is active");
    assert_eq!(gic.msr(1, EOIR1, 5), CPU1);
    assert_eq!(gic.mrs(1, IAR1), 5);
}

#[test]
fn a_masked_priority_is_signalled_once_the_mask_opens() {
    started!(gic);
    assert_eq!(gic.msr(0, PMR, 0xa0), Kicks::NONE);
    assert_eq!(gic.line(40, true), Kicks::NONE, "0xa0 is not above 0xa0");
    assert_eq!(gic.signal(0), None);
    assert_eq!(gic.mrs(0, IAR1), 1023);
    assert_eq!(gic.mrs(0, HPPIR1), 40, "which is pending all the same");
    assert_eq!(gic.msr(0, PMR, 0xa8), CPU0);
    assert_eq!(gic.signal(0), Some(Signal::Irq));
    assert_eq!(gic.mrs(0, IAR1), 40);
}

#[test]
fn a_vcpu_that_knows_is_not_kicked_again() {
    started!(gic);
    assert_eq!(gic.line(40, true), CPU0);
    assert_eq!(gic.msr(1, SGI1R, 1 << 24 | 1), Kicks::NONE);
    assert_eq!(gic.signal(0), Some(Signal::Irq));
    assert_eq!(gic.msr(1, SGI1R, 2 << 24 | 1), Kicks::NONE);
    assert_eq!(gic.mrs(0, IAR1), 1, "the lowest number of one priority");
}

#[test]
fn a_more_urgent_interrupt_preempts_and_the_running_priority_comes_back() {
    started!(gic);
    assert_eq!(gic.line(40, true), CPU0);
    gic.take(0, 40);
    assert_eq!(gic.mrs(0, RPR), 0xa0);
    let _ = gic.write(REDIST, 0x1_0401, 1, 0x40).unwrap();
    assert_eq!(gic.msr(1, SGI1R, 1 << 24 | 1), CPU0);
    gic.take(0, 1);
    assert_eq!(gic.mrs(0, RPR), 0x40);
    assert_eq!(gic.mrs(0, AP1R0), 1 << 8 | 1 << 20);
    assert_eq!(gic.msr(0, EOIR1, 1), Kicks::NONE);
    assert_eq!(gic.mrs(0, RPR), 0xa0);
    assert_eq!(gic.msr(0, EOIR1, 40), CPU0, "the line is high");
    assert_eq!(gic.mrs(0, RPR), 0xff);
}

#[test]
fn the_binary_point_decides_what_preempts() {
    started!(gic);
    let _ = gic.write(DIST, 0x428, 1, 0xb8).unwrap();
    // The upper 3 bits: 0xa0 and 0xb8 are the same to it.
    assert_eq!(gic.msr(0, BPR1, 5), Kicks::NONE);
    assert_eq!(gic.line(40, true), CPU0);
    gic.take(0, 40);
    assert_eq!(gic.mrs(0, RPR), 0xa0);
    assert_eq!(gic.msr(1, SGI1R, 1 << 24 | 1), Kicks::NONE);
    assert_eq!(gic.msr(0, EOIR1, 40), CPU0);
    gic.take(0, 1);
    assert_eq!(gic.msr(0, EOIR1, 1), CPU0);
    // All 5 bits, the most there are.
    assert_eq!(gic.msr(0, BPR1, 0), Kicks::NONE);
    assert_eq!(gic.mrs(0, BPR1), 3);
    gic.take(0, 40);
    assert_eq!(gic.mrs(0, RPR), 0xb8);
    assert_eq!(gic.msr(1, SGI1R, 1 << 24 | 1), CPU0);
    gic.take(0, 1);
}

#[test]
fn with_eoimode_the_end_drops_the_priority_and_dir_deactivates() {
    started!(gic);
    assert_eq!(gic.msr(0, DIR, 40), Kicks::NONE);
    assert_eq!(gic.msr(0, CTLR, 2), Kicks::NONE);
    assert_eq!(gic.line(40, true), CPU0);
    assert_eq!(gic.mrs(0, IAR1), 40);
    assert_eq!(gic.msr(0, EOIR1, 40), Kicks::NONE);
    assert_eq!(gic.mrs(0, RPR), 0xff);
    assert_eq!(gic.mrs(0, IAR1), 1023, "it is still active");
    assert_eq!(gic.msr(1, DIR, 40), Kicks::NONE, "not in that mode");
    assert_eq!(gic.signal(0), None);
    assert_eq!(gic.msr(0, DIR, 40), CPU0);
}

#[test]
fn an_edge_that_is_over_is_not_lost_and_a_level_is() {
    started!(gic);
    // As a message arrives: up and down again before anyone looks.
    let pulse = Op::Lines(0, 0, 1 << 8);
    assert_eq!(gic.apply(pulse), Ok((0, Kicks::NONE)));
    assert_eq!(gic.poke(DIST, 0xc08, 2 << 16), Kicks::NONE);
    assert_eq!(gic.apply(pulse), Ok((0, CPU0)));
    assert_eq!(gic.mrs(0, IAR1), 40);
    assert_eq!(gic.msr(0, EOIR1, 40), Kicks::NONE);
}

/// Two devices share an interrupt, and the second one's rise comes while the first one's line is still high and its interrupt is
/// being handled. The handler may have looked at the second device before that, so it has to run again.
#[test]
fn a_rise_of_a_line_that_is_high_already_is_an_edge_of_its_own() {
    let (cpus, spis) = memory(1, 64);
    let gic = Gic::new(&cpus, &spis).unwrap();
    gic.start();
    let _ = gic.poke(DIST, 0xc08, 0b10 << 16);
    let [level, raised] = [1 << 8; 2].map(AtomicU64::new);
    let _ = gic.move_lines(0, &level, &raised);
    gic.take(0, 40);
    raised.fetch_or(1 << 8, SeqCst);
    let _ = gic.move_lines(0, &level, &raised);
    // Both have pulsed, and the one line goes down once.
    level.store(0, SeqCst);
    let _ = gic.move_lines(0, &level, &raised);
    let _ = gic.msr(0, EOIR1, 40);
    gic.take(0, 40);
    let _ = gic.msr(0, EOIR1, 40);
    assert_eq!(gic.signal(0), None);
}

#[test]
fn a_disabled_interrupt_stays_pending_and_is_not_acknowledged() {
    started!(gic);
    assert_eq!(gic.line(40, true), CPU0);
    assert_eq!(gic.poke(DIST, 0x184, 1 << 8), Kicks::NONE);
    assert_eq!(gic.signal(0), None, "it was withdrawn after the kick");
    assert_eq!(gic.mrs(0, IAR1), 1023);
    assert_eq!(gic.read(DIST, 0x204, 4), Ok(1 << 8));
    assert_eq!(gic.poke(DIST, 0x104, 1 << 8), CPU0);
    assert_eq!(gic.mrs(0, IAR1), 40);
}

#[test]
fn a_pending_interrupt_follows_its_route() {
    started!(gic);
    assert_eq!(gic.line(40, true), CPU0);
    assert_eq!(gic.write(DIST, 0x6140, 8, 1), Ok(CPU1));
    assert_eq!(gic.signal(0), None);
    assert_eq!(gic.mrs(0, IAR1), 1023);
    gic.take(1, 40);
    assert_eq!(gic.msr(1, EOIR1, 40), CPU1);
    // To no vCPU, then to any.
    assert_eq!(gic.write(DIST, 0x6140, 8, 0x100), Ok(Kicks::NONE));
    assert_eq!(gic.signal(1), None);
    assert_eq!(gic.write(DIST, 0x6140, 8, 1 << 31), Ok(CPU0));
}

#[test]
fn an_interrupt_for_any_vcpu_leaves_one_that_stops_taking_part() {
    started!(gic);
    assert_eq!(gic.write(DIST, 0x6140, 8, 1 << 31), Ok(Kicks::NONE));
    assert_eq!(gic.line(40, true), CPU0);
    assert_eq!(gic.msr(0, IGRPEN1, 0), CPU1);
    assert_eq!(gic.signal(0), None);
    assert_eq!(gic.mrs(0, IAR1), 1023);
    assert_eq!(gic.poke(REDIST, REDISTRIBUTOR_SIZE + 0x14, 2), Kicks::NONE);
    assert_eq!(gic.signal(1), None);
    assert_eq!(gic.msr(0, IGRPEN1, 1), CPU0);
    assert_eq!(gic.mrs(0, IAR1), 40);
}

#[test]
fn a_sleeping_vcpu_is_woken_and_acknowledges_nothing_before_it_is_awake() {
    started!(gic);
    assert_eq!(gic.poke(REDIST, 0x14, 2), Kicks::NONE);
    assert_eq!(gic.read(REDIST, 0x14, 4), Ok(6));
    assert_eq!(gic.msr(1, SGI1R, 1 << 24 | 1), CPU0);
    assert_eq!(gic.signal(0), Some(Signal::Wake));
    assert_eq!(gic.mrs(0, IAR1), 1023);
    assert_eq!(gic.poke(REDIST, 0x14, 0), CPU0);
    assert_eq!(gic.signal(0), Some(Signal::Irq));
    assert_eq!(gic.mrs(0, IAR1), 1);
}

#[test]
fn a_group_0_interrupt_is_an_fiq_and_has_registers_of_its_own() {
    started!(gic);
    assert_eq!(gic.poke(DIST, 0, 3), Kicks::NONE);
    assert_eq!(gic.msr(0, IGRPEN0, 1), Kicks::NONE);
    assert_eq!(gic.poke(DIST, 0x84, !(1 << 8)), Kicks::NONE);
    assert_eq!(gic.line(40, true), CPU0);
    assert_eq!(gic.signal(0), Some(Signal::Fiq));
    // Less urgent, and hidden until the other is gone.
    let _ = gic.write(REDIST, 0x1_0401, 1, 0xc0).unwrap();
    assert_eq!(gic.msr(1, SGI1R, 1 << 24 | 1), Kicks::NONE);
    assert_eq!(gic.mrs(0, IAR1), 1023);
    assert_eq!(gic.poke(DIST, 0x184, 1 << 8), CPU0);
    assert_eq!(gic.signal(0), Some(Signal::Irq));
    assert_eq!(gic.poke(DIST, 0x104, 1 << 8), CPU0);
    assert_eq!(gic.signal(0), Some(Signal::Fiq));
    assert_eq!(gic.mrs(0, IAR0), 40);
    assert_eq!(gic.signal(0), None);
    assert_eq!(gic.msr(0, EOIR1, 40), Kicks::NONE, "the wrong register");
    assert_eq!(gic.mrs(0, RPR), 0xa0);
    assert_eq!(gic.msr(0, EOIR0, 40), CPU0);
}

#[test]
fn an_interrupt_that_moves_away_uncovers_what_it_hid() {
    started!(gic);
    assert_eq!(gic.poke(DIST, 0, 3), Kicks::NONE);
    assert_eq!(gic.msr(1, IGRPEN0, 1), Kicks::NONE);
    // Interrupt 40, for any vCPU, in group 0, and an SGI that is less urgent.
    assert_eq!(gic.poke(DIST, 0x84, !(1 << 8)), Kicks::NONE);
    assert_eq!(gic.write(DIST, 0x6140, 8, 1 << 31), Ok(Kicks::NONE));
    let _ = gic
        .write(REDIST, REDISTRIBUTOR_SIZE + 0x1_0401, 1, 0xc0)
        .unwrap();
    assert_eq!(gic.line(40, true), CPU1);
    assert_eq!(gic.signal(1), Some(Signal::Fiq));
    assert_eq!(gic.msr(0, SGI1R, 1 << 24 | 0b10), Kicks::NONE);
    assert_eq!(gic.msr(0, IGRPEN0, 1), CPU0 | CPU1);
    assert_eq!(gic.signal(0), Some(Signal::Fiq));
    gic.take(1, 1);
}

#[test]
fn an_sgi_reaches_its_list_of_vcpus_or_all_others() {
    let (cpus, spis) = memory(40, 0);
    let gic = Gic::new(&cpus, &spis).unwrap();
    gic.start();
    // Aff1 = 1: vCPUs 16 to 31.
    assert_eq!(
        gic.msr(3, SGI1R, 1 << 24 | 1 << 16 | 0x8001),
        Kicks(0x8001_0000)
    );
    assert_eq!(
        gic.msr(3, SGI1R, 1 << 24 | 2 << 16 | 0xffff),
        Kicks(0xff << 32)
    );
    assert_eq!(gic.msr(3, SGI1R, 1 << 24 | 1 << 32 | 0xffff), Kicks::NONE);
    let others = 0xff_ffff_ffff & !(0x8001_0000 | 0xff << 32 | 1 << 3);
    assert_eq!(gic.msr(3, SGI1R, 1 << 24 | 1 << 40), Kicks(others));
    // These two reach interrupts of group 0 alone.
    assert_eq!(gic.msr(3, SGI0R, 2 << 24 | 0xffff), Kicks::NONE);
    assert_eq!(gic.msr(3, ASGI1R, 2 << 24 | 0xffff), Kicks::NONE);
    assert_eq!(gic.mrs(16, IAR1), 1);
    assert_eq!(
        gic.read(REDIST, 39 * REDISTRIBUTOR_SIZE + 8, 8),
        Ok(0x207_0000_2710)
    );
}

/// All 64 have a number of their own in both, and a system finds the redistributor and the sender's word by it.
#[test]
fn vcpus_that_are_numbered_in_a_row_are_reached_by_ranges_of_16() {
    let (cpus, spis) = memory(40, 32);
    let gic = Gic::new(&cpus, &spis).unwrap().numbered(Numbering::InARow);
    gic.start();
    let sgi = |range: u64, list: u64| 1 << 24 | range << 44 | list;
    assert_eq!(gic.msr(3, SGI1R, sgi(0, 0x8001)), Kicks(0x8001));
    assert_eq!(gic.msr(3, SGI1R, sgi(1, 0x8001)), Kicks(0x8001_0000));
    // Eight of the third sixteen are there.
    assert_eq!(gic.msr(3, SGI1R, sgi(2, 0xffff)), Kicks(0xff << 32));
    assert_eq!(gic.msr(3, SGI1R, sgi(4, 0xffff)), Kicks::NONE);
    // Nobody has another Aff1.
    assert_eq!(gic.msr(3, SGI1R, sgi(0, 1 << 16 | 0xffff)), Kicks::NONE);
    assert_eq!(gic.mrs(16, IAR1), 1);
    // The system is told that there are ranges, and by which number each vCPU goes.
    assert_eq!(gic.read(DIST, 4, 4).unwrap() >> 26 & 1, 1);
    assert_eq!(gic.mrs(0, CTLR) >> 18 & 1, 1);
    let typer = |cpu: u32| gic.read(REDIST, cpu * REDISTRIBUTOR_SIZE + 8, 8);
    assert_eq!(typer(16), Ok(0x10_0000_1000));
    assert_eq!(typer(39), Ok(0x27_0000_2710));
    // An interrupt goes to vCPU 17 by its number.
    assert_eq!(gic.write(DIST, 0x6000 + 8 * 40, 8, 0x11), Ok(Kicks::NONE));
    assert_eq!(gic.line(40, true), Kicks(1 << 17));
}

#[test]
fn up_to_16_vcpus_are_the_same_machine_in_both_numberings() {
    let [first, second] = [Numbering::By16, Numbering::InARow].map(|numbering| {
        let (cpus, spis) = memory(16, 32);
        let gic = Gic::new(&cpus, &spis).unwrap().numbered(numbering);
        let typers = (0..16).map(|cpu| gic.read(REDIST, cpu * REDISTRIBUTOR_SIZE + 8, 8));
        let shown: Vec<_> = typers.chain([gic.read(DIST, 4, 4)]).collect();
        gic.start();
        // What is no range selector there is not looked at.
        let kicks = gic.msr(0, SGI1R, 1 << 24 | 1 << 44 | 0b1010);
        (shown, gic.mrs(0, CTLR), kicks)
    });
    assert_eq!(first, second);
    assert_eq!(first.2, Kicks(0b1010));
}

#[test]
fn a_vcpu_is_found_by_its_affinity_and_by_no_other() {
    for numbering in [Numbering::By16, Numbering::InARow] {
        for cpu in 0..crate::MAX_CPUS {
            let affinity = numbering.affinity(cpu);
            assert_eq!(numbering.vcpu(affinity, crate::MAX_CPUS), Some(cpu));
            assert_eq!(numbering.vcpu(affinity, cpu), None);
        }
    }
    assert_eq!(Numbering::By16.vcpu(0x10, 64), None);
    assert_eq!(Numbering::InARow.vcpu(0x100, 64), None);
}

#[test]
fn a_started_vcpu_has_its_interface_as_after_a_reset() {
    started!(gic);
    assert_eq!(gic.line(40, true), CPU0);
    assert_eq!(gic.mrs(0, IAR1), 40);
    assert_eq!(gic.reset_interface(0), Kicks::NONE);
    let registers = [PMR, RPR, IGRPEN1, AP1R0, AP0R0, BPR0, BPR1].map(|r| gic.mrs(0, r));
    assert_eq!(registers, [0, 0xff, 0, 0, 0, 2, 3]);
}

#[test]
fn what_is_not_there_is_named() {
    let (cpus, spis) = memory(1, 40);
    let gic = Gic::new(&cpus, &spis).unwrap();
    let refused = |register, why| Err(Refused { register, why });
    let read = |frame, offset, size| gic.read(frame, offset, size);
    assert_eq!(read(DIST, 0xf00, 4), refused("GICD_SGIR", Why::Missing));
    assert_eq!(read(DIST, 0x100, 8), refused("GICD_ISENABLER", Why::Size));
    assert_eq!(read(DIST, 0x402, 4), refused("GICD_IPRIORITYR", Why::Size));
    assert_eq!(
        read(DIST, 0x10c, 4),
        refused("GICD_ISENABLER", Why::Missing)
    );
    assert_eq!(read(DIST, 0x108, 4), Ok(0), "interrupts 64 to 71 and none");
    assert_eq!(
        read(REDIST, 0x70, 8),
        refused("GICR_PROPBASER", Why::Missing)
    );
    assert_eq!(
        read(DIST, 0x24, 4),
        refused("a reserved offset", Why::Missing)
    );
    let nobody = "the redistributor of no vCPU";
    assert_eq!(read(REDIST, 0x2_0000, 4), refused(nobody, Why::Missing));
    assert_eq!(
        gic.read_register(0, number(EOIR1)),
        refused("ICC_EOIR1_EL1", Why::WriteOnly)
    );
    assert_eq!(
        gic.write_register(0, number(IAR1), 0).unwrap_err().why,
        Why::ReadOnly
    );
    // Hypervisors and secure monitors have it: ICC_SRE_EL2.
    let missing = gic.read_register(0, number([4, 12, 9, 5])).unwrap_err();
    assert_eq!(missing.why, Why::Missing);
}

#[test]
fn a_controller_of_an_impossible_size_is_refused() {
    let size = |cpus, spis| {
        let (cpus, spis) = memory(cpus, spis);
        Gic::new(&cpus, &spis).map(|gic| gic.read(DIST, 4, 4).unwrap() & 0x1f)
    };
    assert_eq!(size(64, 988), Ok(31));
    assert_eq!(size(1, 0), Ok(0));
    assert_eq!(size(0, 32), Err(BadSize { cpus: 0, spis: 32 }));
    assert_eq!(size(65, 32), Err(BadSize { cpus: 65, spis: 32 }));
    assert_eq!(size(1, 989), Err(BadSize { cpus: 1, spis: 989 }));
}

/// Numbers that are the same in every run.
pub(crate) struct Random(pub(crate) u64);

impl Random {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }

    pub(crate) fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }

    pub(crate) fn of<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len())]
    }

    /// A priority, more often one of a few.
    fn priority(&mut self) -> u64 {
        let any = self.next() & 0xff;
        self.of(&[0x20, 0x40, 0x48, 0x80, 0xa0, 0xf8, any])
    }

    /// An access to a register about interrupt `intid`, as seen by `cpu` where it has its own.
    fn about(&mut self, cpu: usize, intid: u32) -> Op {
        let (frame, base) = if intid < 32 {
            (REDIST, REDISTRIBUTOR_SIZE * cpu as u32 + 0x1_0000)
        } else {
            (DIST, 0)
        };
        let word = intid / 32 * 4;
        let bit = 1 << (intid % 32);
        // The bits of all others, mostly as they are after `start`.
        let noise = self.of(&[0, 0, 0, u64::MAX, self.0 ^ self.0 >> 9]);
        let (at, size, value) = match self.below(12) {
            0 => (
                0x80 + word,
                4,
                self.of(&[0, bit, u64::MAX, u64::MAX]) ^ noise & 6,
            ),
            1..5 => {
                let set = 0x80 * self.of(&[2, 2, 2, 4, 6]);
                (set + word, 4, bit | noise)
            }
            5..8 => (0x80 * self.of(&[3, 5, 5, 7, 7]) + word, 4, bit | noise),
            8 => (0x400 + intid, 1, self.priority()),
            9 => (0x400 + intid / 4 * 4, 4, self.priority() * 0x0101_0101),
            10 => {
                let edges = self.of(&[0, 0xaaaa_aaaa, self.0 >> 7]);
                (0xc00 + intid / 16 * 4, 4, edges)
            }
            _ => {
                let any = self.next();
                let route = self.of(&[0, 1, 2, 1 << 31, 1 << 31, 0x100, 0x11, 1 << 32, any]);
                if intid < 32 {
                    (0x80 + word, 4, u64::MAX)
                } else {
                    (0x6000 + 8 * intid, 8, route)
                }
            }
        };
        if self.below(4) == 0 {
            Op::Read(frame, base + at, size)
        } else {
            Op::Write(frame, base + at, size, value)
        }
    }

    /// Something that a machine does which has something to do with `cpu` and `FEW`.
    pub(crate) fn op(&mut self, cpus: usize, cpu: usize) -> Op {
        let intid = self.of(&FEW);
        let any = self.next();
        match self.below(40) {
            0..12 => self.about(cpu, intid),
            12 => Op::Write(DIST, 0, 4, self.of(&[0, 1, 2, 2, 3, 3, 3, 3])),
            13 => {
                let waker = REDISTRIBUTOR_SIZE * cpu as u32 + 0x14;
                Op::Write(REDIST, waker, 4, self.of(&[0, 0, 0, 2]))
            }
            14..18 => {
                let range = any >> 16 & 1;
                let lists = [
                    1 << cpu,
                    any & 0xffff,
                    1 << 40,
                    any & 0xff_ffff,
                    range << 44 | any & 0xffff,
                ];
                let list = self.of(&lists);
                let register = self.of(&[SGI1R, SGI1R, SGI1R, SGI0R, ASGI1R]);
                Op::Msr(cpu, register, u64::from(intid % 4) << 24 | list)
            }
            18..21 => Op::Ppi(cpu, self.of(&[27, 30]), any & 1 != 0),
            21..25 => {
                let raised = any >> 3 & any;
                Op::Lines(0, any | raised, raised)
            }
            25 => Op::Msr(cpu, self.of(&[IGRPEN0, IGRPEN1]), u64::from(any & 7 != 0)),
            26..29 => Op::Msr(cpu, PMR, self.of(&[0, 0xa0, 0xf0, 0xff, any & 0xff])),
            29 => Op::Msr(cpu, self.of(&[BPR0, BPR1]), any & 7),
            30 => Op::Msr(cpu, CTLR, any & self.of(&[0, 0, 1, 2, 3])),
            31 => {
                let register = self.of(&[AP0R0, AP1R0]);
                Op::Msr(cpu, register, self.of(&[0, 0, 0, any]))
            }
            32 => Op::Msr(
                cpu,
                self.of(&[EOIR0, EOIR1]),
                self.of(&[intid.into(), 1023]),
            ),
            33..35 => Op::Msr(cpu, DIR, intid.into()),
            35 if any & 7 == 0 => Op::ResetInterface(cpu),
            35 => Op::Msr(self.below(cpus), EOIR1, any),
            // Any register of CRn 12 at all, but for the acknowledging ones.
            36 => {
                let register = [0, 12, 8 + (any & 7) as u16, 1 + (any >> 8) as u16 % 7];
                if any & 1 << 20 == 0 {
                    Op::Mrs(cpu, register)
                } else {
                    Op::Msr(cpu, register, any >> 32)
                }
            }
            37 => {
                let offset = (any as u32 & 0xffff) >> (any >> 32 & 15);
                Op::Read(DIST, offset, self.of(&[1, 2, 4, 4, 4, 8]))
            }
            38 => {
                let offset = (any as u32 & 0xffff) >> (any >> 32 & 15);
                let frame = REDISTRIBUTOR_SIZE * self.below(cpus + 1) as u32;
                let offset = frame + (any as u32 & 0x1_0000) + offset;
                Op::Read(REDIST, offset, self.of(&[1, 2, 4, 4, 4, 8]))
            }
            _ => Op::Mrs(cpu, self.of(&[RPR, HPPIR1, PMR, BPR1, CTLR, AP1R0])),
        }
    }
}

/// What a vCPU's part of the monitor knows.
#[derive(Clone, Default)]
struct Knows {
    look: bool,
    kicked_since: bool,
    answer: Option<Signal>,
    /// Acknowledged and not yet ended, with their groups.
    handling: Vec<(u64, usize)>,
}

/// One random run. Returns the kicks, and those that found nothing new.
fn compare(
    seed: u64,
    (cpus, numbering): (usize, Numbering),
    spis: usize,
    steps: usize,
) -> (u64, u64) {
    let mut random = Random(seed);
    let (cpu_memory, spi_memory) = memory(cpus, spis);
    let gic = Gic::new(&cpu_memory, &spi_memory)
        .unwrap()
        .numbered(numbering);
    let in_aff0 = match numbering {
        Numbering::By16 => 16,
        Numbering::InARow => 256,
    };
    let mut model = Model::new(cpus, spis, in_aff0);
    let mut knows = std::vec![Knows::default(); cpus];
    let (mut kicked, mut unneeded) = (0, 0);
    // As `Gic::start`, through the same door as everything else.
    let mut first = std::vec![Op::Write(DIST, 0, 4, 3)];
    for word in 1..=spis as u32 / 32 {
        first.push(Op::Write(DIST, 0x80 + 4 * word, 4, u64::MAX));
        first.push(Op::Write(DIST, 0x100 + 4 * word, 4, u64::MAX));
    }
    for cpu in 0..cpus {
        let base = REDISTRIBUTOR_SIZE * cpu as u32;
        first.push(Op::Write(REDIST, base + 0x14, 4, 0));
        first.push(Op::Write(REDIST, base + 0x1_0080, 4, u64::MAX));
        first.push(Op::Write(REDIST, base + 0x1_0100, 4, u64::MAX));
        first.extend([PMR, IGRPEN0, IGRPEN1].map(|register| Op::Msr(cpu, register, 0xff)));
    }
    first.reverse();
    for step in 0..steps {
        let cpu = random.below(cpus);
        let op = first.pop().unwrap_or_else(|| {
            // Half of the time, what a handler does.
            match (random.below(4), knows[cpu].handling.last()) {
                (0, _) => Op::Mrs(cpu, random.of(&[IAR1, IAR1, IAR0])),
                (1, Some((intid, group))) => Op::Msr(cpu, [EOIR0, EOIR1][*group], *intid),
                _ => random.op(cpus, cpu),
            }
        });
        let real = gic.apply(op);
        let plain = model.apply(op);
        assert_eq!(
            real.map(|(value, _)| value).ok(),
            plain,
            "seed {seed} step {step}: {op:?}"
        );
        match op {
            Op::Mrs(cpu, register @ (IAR0 | IAR1)) if plain != Some(1023) => {
                let group = usize::from(register == IAR1);
                knows[cpu].handling.push((plain.unwrap(), group));
            }
            Op::Msr(cpu, EOIR0 | EOIR1, _) => drop(knows[cpu].handling.pop()),
            _ => {}
        }
        let kicks = real.map_or(Kicks::NONE, |(_, kicks)| kicks);
        for (cpu, knows) in knows.iter_mut().enumerate() {
            let signal = model.signal(cpu);
            if kicks.contains(cpu) {
                kicked += 1;
                let known = knows.look && !knows.kicked_since && knows.answer == signal;
                unneeded += u64::from(signal.is_none() || known);
                knows.look = true;
                knows.kicked_since = true;
            }
            assert_eq!(gic.waits(cpu), signal.is_some(), "after {op:?}");
            // The vCPU knows, or will have asked before it goes on.
            assert!(
                signal.is_none() || knows.kicked_since || knows.answer == signal,
                "seed {seed} step {step}: vCPU {cpu} is not told of {signal:?} after {op:?}"
            );
            if knows.look && random.below(3) == 0 {
                knows.answer = gic.signal(cpu);
                assert_eq!(
                    knows.answer, signal,
                    "seed {seed} step {step}: vCPU {cpu}, {op:?}"
                );
                knows.look = signal.is_some();
                knows.kicked_since = false;
            }
        }
        assert_eq!(Kicks(kicks.0 >> cpus), Kicks::NONE);
    }
    (kicked, unneeded)
}

#[test]
fn random_runs_equal_the_plain_model() {
    let mut all = (0, 0);
    for seed in 0..240 {
        let (cpus, spis, steps) = [
            (1, 64, 3000),
            (2, 64, 3000),
            (3, 40, 3000),
            (4, 96, 2000),
            (18, 988, 100),
            (2, 0, 1000),
        ][seed % 6];
        let numbering = [Numbering::By16, Numbering::InARow][seed / 6 % 2];
        let (kicked, unneeded) = compare(seed as u64, (cpus, numbering), spis, steps);
        all = (all.0 + kicked, all.1 + unneeded);
    }
    // One write that changes several interrupts tells of each as it goes.
    assert!(
        all.1 * 100 < all.0,
        "{} of {} kicks were for nothing",
        all.1,
        all.0
    );
}

#[test]
fn every_offset_equals_the_plain_model() {
    let (cpus, spis) = memory(2, 70);
    let gic = Gic::new(&cpus, &spis).unwrap();
    let mut model = Model::new(2, 70, 16);
    let frames = [(DIST, 0, 0x1_0000), (REDIST, REDISTRIBUTOR_SIZE, 0x2_0000)];
    for (frame, base, end) in frames {
        for offset in base..base + end {
            for size in [1, 2, 4, 8] {
                let value = u64::from(offset).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                let write = Op::Write(frame, offset, size, value);
                let read = Op::Read(frame, offset, size);
                for op in [read, write, read] {
                    let real = gic.apply(op).map(|(value, _)| value).ok();
                    assert_eq!(real, model.apply(op), "{op:x?}");
                }
            }
        }
    }
}
