//! Small ARM programs, through the runtime and the translator, on every vCPU at once and at both
//! exception levels.
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

use a64::SysReg;
use by_hand::Translator;
use cache::PAGE as ARM_PAGE;
use el1::{Absent, INTEL_FLAGS, psci};
use runtime::{Memory, Stopped};
use state::Vcpu;
use unit::Ctx;

use super::arm::*;
use super::{meet, rounds};
use crate::vcpus::{self, El};
use crate::{apic, counts, guest, host, log, minute, percpu, start, traps, way, x86};

/// How a program says that all was well, and that it was not.
pub(super) const WELL: u32 = 7;
pub(super) const WRONG: u32 = 1;

/// run-vm's serial port, and a register of it that always says the same.
pub(super) const SERIAL: u64 = 0x0900_0000;
pub(super) const FLAGS: (u64, u64) = (0x18, 0x90);

pub(super) struct Bench {
    pub(super) number: u32,
    pub(super) el: El,
    pub(super) vcpu: &'static mut Vcpu,
    pub(super) host: host::Monitor,
    /// From physical addresses to those that programs use.
    pub(super) base: u64,
    /// Whether addresses of the low half have tags, for units.
    pub(super) tags: bool,
    /// Whether the last program of the kernel's took the short ways.
    pub(super) is_short: bool,
    translator: Translator,
}

/// 1 MiB of the RAM is each vCPU's.
pub(super) fn own(number: u32) -> u64 {
    start::boot().ram.at + (u64::from(number) << 20)
}

/// And this is everyone's.
pub(super) fn shared() -> u64 {
    own(abi::MAX_CPUS)
}

/// Writes a program, or data, of less than an ARM page, by physical address, and drops what was made of
/// the old one.
pub(super) fn load(at: u64, words: &[u32]) {
    for (to, word) in (at..).step_by(4).zip(words) {
        let to = guest::ram(to).unwrap_or_else(|| log::crash(format_args!("{to:#x} is no RAM")));
        // SAFETY: a word of the ARM system's memory.
        unsafe { AtomicU32::from_ptr(to.cast()) }.store(*word, Relaxed);
    }
    for size in [4096, ARM_PAGE] {
        host::cache().drop_frame(cache::frame(at, size as usize / 4));
    }
}

impl Bench {
    /// Runs from `pc` with these registers until the program does something that nothing answers.
    pub(super) fn start(&mut self, pc: u64, registers: &[(usize, u64)]) -> Stopped {
        self.vcpu.cpu.pc = pc;
        self.vcpu.private.ctx = match self.el {
            El::El0 => Ctx(0),
            El::El1 => Ctx::EL1,
        };
        if self.tags {
            self.vcpu.private.ctx.0 |= Ctx::TBI.0;
        }
        for &(at, value) in registers {
            self.vcpu.cpu.x[at] = value;
        }
        super::HEARD[self.number as usize].store(percpu::taken_all(), Relaxed);
        host::run(&mut self.host, self.vcpu, &mut self.translator)
    }

    /// The same, to an `svc` with [`WELL`].
    pub(super) fn run(&mut self, pc: u64, registers: &[(usize, u64)]) {
        assert_eq!(self.start(pc, registers), Stopped::Left);
        // An `svc` is done when it raises its exception.
        let mut word = [0; 4];
        let at = self.vcpu.cpu.pc;
        assert_eq!(self.host.read(self.vcpu, at, &mut word), Ok(()));
        let (word, x) = (u32::from_le_bytes(word), &self.vcpu.cpu.x);
        assert_eq!(word, svc(WELL), "at {at:#x} with {x:x?}");
    }
}

impl Bench {
    /// Once for each vCPU. Not on the stack, which has no room for several of these.
    #[inline(never)]
    pub(super) fn new(number: u32) -> Box<Bench> {
        if number == 0 {
            host::make();
        }
        meet();
        // SAFETY: this vCPU's own, and the only reference to it.
        let vcpu = unsafe { &mut *vcpus::vcpu(number, El::El1) };
        let mut host = host::Monitor::new();
        host.alone = true;
        // SCTLR_EL1 with UCI, nTWE and nTWI: programs may use `ic`, `wfe` and `wfi`.
        vcpu.private.regs[el1::Place::Sctlr as usize] = 1 << 26 | 1 << 18 | 1 << 16;
        Box::new(Bench {
            number,
            el: El::El0,
            vcpu,
            host,
            base: 0,
            tags: false,
            is_short: false,
            translator: host::translator(),
        })
    }
}

pub(super) fn run(number: u32) -> ! {
    let mut b = Bench::new(number);
    tests(number, &mut b)
}

/// Apart from [`run`], as making the bench takes as much of the stack as these do.
#[inline(never)]
fn tests(number: u32, b: &mut Bench) -> ! {
    by_hand(b);
    for el in [El::El0, El::El1] {
        b.el = el;
        all(b);
    }
    kernel_state(b);
    firmware(b);
    kernel_registers(b);
    let_in(b);
    asked_again(b);
    timer_control(b);
    timer_put_off(b);
    control(b);
    barriers(b);
    stripped(b);
    noted(b);
    kept(b);
    vectors(b);
    meet();
    if number != 0 {
        x86::halt();
    }
    minute(b);
    log::log!("all well");
    // PSCI's SYSTEM_SUSPEND, which a timer's interrupt ends. The program goes on at another address with
    // SYSTEM_OFF in X0, by which it switches the machine off.
    load(own(0), &[HVC, svc(WRONG), HVC, svc(WRONG)]);
    apic::ticks(true);
    let registers = [(0, 0xc400_000e), (1, own(0) + 8), (2, 0x8400_0008)];
    b.run(own(0), &registers);
    log::crash(format_args!("the machine is still on"))
}

/// A copy of a vCPU. It is as large as the room that the translator leaves to all others on the stack, so it is made in a frame that
/// is gone behind it.
#[inline(never)]
fn copy(vcpu: &Vcpu) -> Box<Vcpu> {
    Box::new(vcpu.clone())
}

pub(super) fn all(b: &mut Bench) {
    for (name, test) in [
        ("calls", calls as fn(&mut Bench)),
        ("recursion", recursion),
        ("own code changed", own_code),
        ("shared code changed", shared_code),
        ("sleepers", sleepers),
    ] {
        meet();
        if b.number == 0 {
            log::log!("{:?}: {name}", b.el);
        }
        test(b);
    }
}

/// The monitor's own accesses to the ARM system's memory.
fn by_hand(b: &mut Bench) {
    let host = &mut b.host;
    let ram = start::boot().ram;
    let bytes: Box<[u8]> = (0..64).map(|n| n + 64 * (b.number as u8 & 3)).collect();
    let at = own(b.number);
    for offset in 0..9 {
        for len in 0..40 {
            let bytes = &bytes[offset..offset + len];
            assert_eq!(host.write(b.vcpu, at + offset as u64, bytes), Ok(()));
            let mut back = [0xee; 40];
            let to = &mut back[..len];
            assert_eq!(host.read(b.vcpu, at + offset as u64, to), Ok(()));
            assert_eq!(to, bytes);
        }
    }
    // Beyond the last physical address, and across it.
    let end = 1 << start::boot().pa_bits;
    for (from, bad) in [(end - 3, end), (end, end), (u64::MAX - 1, u64::MAX - 1)] {
        assert_eq!(host.read(b.vcpu, from, &mut [0; 8]), Err(bad));
        assert_eq!(host.write(b.vcpu, from, &[1; 8]), Err(bad));
    }
    assert!(guest::ram(ram.at + ram.len - 1).is_some());
    assert!(guest::ram(ram.at + ram.len).is_none());
    // Where there is no RAM are the VMM's devices: run-vm's serial port, idle.
    for len in [1, 2, 4, 8] {
        let mut flags = [0xee; 8];
        let done = host.read(b.vcpu, SERIAL + FLAGS.0, &mut flags[..len]);
        assert_eq!(done, Ok(()));
        assert_eq!(flags[..len], FLAGS.1.to_le_bytes()[..len]);
    }
    if b.number == 0 {
        for byte in b"by hand\n" {
            assert_eq!(host.write(b.vcpu, SERIAL, &[*byte]), Ok(()));
        }
    }
}

/// What only EL1 may do, and a unit does itself.
fn kernel_state(b: &mut Bench) {
    const KERNEL: u64 = 0xffff_fe00_1234_5678;
    const PROGRAM: u64 = 0x0000_7000_1234_5678;
    const BIT_55: u64 = 1 << 55;
    let at = own(b.number);
    for (pan, now) in [(PAN_ON, 1), (PAN_OFF, 0)] {
        load(
            at,
            &[
                pan,
                msr(SysReg::TPIDR_EL1, 0),
                mrs(1, SysReg::TPIDR_EL1),
                xpaci(2),
                xpaci(3),
                xpaci(4),
                xpaci(5),
                sttr(3, 6, 8),
                ldtr(7, 6, 8),
                svc(WELL),
            ],
        );
        let signed = [KERNEL & !(0xff << 47) | BIT_55, PROGRAM | 0x7f << 47];
        let [kernel, program] = signed;
        b.run(
            at,
            &[
                (0, at),
                (2, KERNEL),
                (3, PROGRAM),
                (4, kernel),
                (5, program),
                (6, at + ARM_PAGE),
            ],
        );
        let x = &b.vcpu.cpu.x;
        assert_eq!(x[1..6], [at, KERNEL, PROGRAM, KERNEL, PROGRAM]);
        assert_eq!((x[7], b.vcpu.private.pan), (PROGRAM, now));
    }
}

/// The registers of an exception, the other stack pointer and the masks of interrupts.
fn kernel_registers(b: &mut Bench) {
    const SP: u32 = 31;
    const NUMBER: u64 = 0xffff_fe00_1234_5670;
    let at = own(b.number);
    let program = [
        msr_spsel(1),
        msr(SysReg::SP_EL0, 10),
        mrs(11, SysReg::SP_EL0),
        add(12, SP, 0),
        msr_spsel(0),
        add(13, SP, 0),
        add(SP, SP, 16),
        msr_spsel(0),
        msr_spsel(1),
        mrs(14, SysReg::SP_EL0),
        add(15, SP, 0),
        msr(SysReg::ELR_EL1, 10),
        mrs(16, SysReg::ELR_EL1),
        msr(SysReg::SPSR_EL1, 10),
        mrs(17, SysReg::SPSR_EL1),
        msr_daifset(15),
        mrs(18, SysReg::DAIF),
        msr_daifclr(2),
        mrs(19, SysReg::DAIF),
        msr(SysReg::DAIF, 10),
        mrs(20, SysReg::DAIF),
        msr(SysReg::DAIF, SP),
        mrs(21, SysReg::DAIF),
        msr(SysReg::FAR_EL1, 10),
        mrs(22, SysReg::FAR_EL1),
        MSR_DIT_1,
        mrs(23, SysReg::DIT),
        msr(SysReg::DIT, SP),
        mrs(24, SysReg::DIT),
        msr(INTEL_FLAGS, 10),
        mrs(25, INTEL_FLAGS),
        msr(INTEL_FLAGS, SP),
        mrs(26, INTEL_FLAGS),
        svc(WELL),
    ];
    load(at, &program);
    b.run(at, &[(10, NUMBER)]);
    let x = &b.vcpu.cpu.x;
    assert_eq!([x[11], x[13], x[14]], [NUMBER, NUMBER, NUMBER + 16]);
    assert_eq!((x[12], b.vcpu.cpu.sp), (x[15], x[15]));
    assert_eq!([x[16], x[17]], [NUMBER, NUMBER & 0xffff_ffff]);
    assert_eq!([x[18], x[19]], [0x3c0, 0x340]);
    assert_eq!([x[20], x[21], x[22]], [NUMBER & 0x3c0, 0, NUMBER]);
    assert_eq!([x[23], x[24]], [1 << 24, 0]);
    assert_eq!([x[25], x[26]], [NUMBER, 0]);
    let program = [
        mrs(1, SysReg::SPSEL),
        msr_spsel(0),
        mrs(2, SysReg::SPSEL),
        msr_spsel(1),
        mrs(3, SysReg::CURRENTEL),
        PAN_ON,
        mrs(4, SysReg::PAN),
        PAN_OFF,
        mrs(5, SysReg::PAN),
        msr_ssbs(1),
        mrs(6, SysReg::SSBS),
        msr_ssbs(0),
        mrs(7, SysReg::SSBS),
        msr(SysReg::SSBS, 10),
        mrs(8, SysReg::SSBS),
        msr(SysReg::SSBS, SP),
        mrs(9, SysReg::SSBS),
        // To set UAO is the host's to do, to clear it is not.
        msr(SysReg::UAO, 10),
        mrs(11, SysReg::UAO),
        mrs(12, SysReg::PAN),
        msr(SysReg::UAO, SP),
        mrs(13, SysReg::UAO),
        svc(WELL),
    ];
    load(at, &program);
    b.run(at, &[(10, !0)]);
    let x = &b.vcpu.cpu.x;
    assert_eq!([x[1], x[2], x[3]], [1, 0, 1 << 2]);
    assert_eq!([x[4], x[5], x[12]], [1 << 22, 0, 0]);
    assert_eq!([x[6], x[7], x[8], x[9]], [1 << 12, 0, 1 << 12, 0]);
    assert_eq!([x[11], x[13]], [1 << 23, 0]);
    // A CPU without them.
    for (absent, register) in [(Absent::PAN, SysReg::PAN), (Absent::UAO, SysReg::UAO)] {
        for word in [mrs(1, register), msr(register, SP)] {
            b.vcpu.private.regs[el1::Place::Absent as usize] = absent.into();
            load(at, &[word, svc(WRONG)]);
            assert_eq!(b.start(at, &[]), Stopped::Left);
            assert_eq!(b.vcpu.cpu.pc, at, "{word:#x}");
        }
    }
    b.vcpu.private.regs[el1::Place::Absent as usize] = 0;
}

/// The control register of the virtual timer is read without the host where the answer is known, and by the host where
/// it depends on the time. A timer's interrupt may come at any point here, so the line is only high where it may be.
fn timer_control(b: &mut Bench) {
    const ON: u64 = 1;
    const MASKED: u64 = 2;
    const MET: u64 = 4;
    const LATER: u64 = u64::MAX;
    let at = own(b.number);
    let places = [
        el1::Place::CntvCtl,
        el1::Place::TimerLines,
        el1::Place::CntvCval,
    ]
    .map(|place| place as usize);
    let before = places.map(|place| b.vcpu.private.regs[place]);
    load(at, &[mrs(1, SysReg::CNTV_CTL_EL0), svc(WELL)]);
    for (control, line, deadline, value) in [
        (0, 0, 0, 0),
        (MASKED, 0, 0, MASKED),
        (ON, 1, 0, ON | MET),
        (ON, 0, 0, ON | MET),
        (ON, 0, LATER, ON),
        (ON | MASKED, 0, 0, ON | MASKED | MET),
        (ON | MASKED, 0, LATER, ON | MASKED),
    ] {
        for (place, value) in places.into_iter().zip([control, line, deadline]) {
            b.vcpu.private.regs[place] = value;
        }
        b.run(at, &[(1, !0)]);
        assert_eq!(
            b.vcpu.cpu.x[1], value,
            "{control}, line {line}, {deadline:#x}"
        );
    }
    for (place, before) in places.into_iter().zip(before) {
        b.vcpu.private.regs[place] = before;
    }
}

/// A write of the timer's distance sets its deadline, and has the host see to the CPU's timer only if that may come too
/// late, or the write ends an interrupt. An interrupt of the CPU's timer has it do so too, whatever is written.
fn timer_put_off(b: &mut Bench) {
    const HIGH: u64 = 1;
    const NEVER: u64 = u64::MAX;
    let at = own(b.number);
    let places = [
        el1::Place::CntvCtl,
        el1::Place::TimerLines,
        el1::Place::TimerFrom,
        el1::Place::CntvCval,
    ]
    .map(|place| place as usize);
    let before = places.map(|place| b.vcpu.private.regs[place]);
    let write = msr(SysReg::CNTV_TVAL_EL0, 1);
    load(at, &[write, svc(WELL)]);
    let counter = (b.vcpu.shown.cntvct_mul, b.vcpu.shown.cntvct_offset);
    (b.vcpu.shown.cntvct_mul, b.vcpu.shown.cntvct_offset) = (1 << 26, 1 << 40);
    let now = |b: &Bench| el1::timer::count(&b.vcpu.shown, x86::rdtsc());
    let waits = || percpu::me().marks.get() >> (apic::TIMER - 0xe0) & 1 != 0;
    let (far, soon) = (now(b) + (1 << 30), now(b) + (1 << 20));
    for (line, from, value, asks) in [
        (0, 0, 0x4000_0000, false),
        (0, soon, 0x4000_0000, false),
        // The upper half of the register doesn't count, and the lower one has a sign.
        (0, soon, 0x7_4000_0000, false),
        (0, far + (1 << 30), 0x4000_0000, true),
        // `soon` may be over by then, if the host has had other work for the CPU.
        (0, far, 0xffff_ffff, true),
        (HIGH, NEVER, 0x4000_0000, true),
    ] {
        let [line_then, from_then] = loop {
            // The timer is masked, so that none of this interrupts the ARM CPU.
            for (place, value) in places.into_iter().zip([0b11, line, from, 0]) {
                b.vcpu.private.regs[place] = value;
            }
            let ahead = i64::from(value as i32);
            // In this order, so that one that comes in between is seen.
            let (taken, waits) = (percpu::taken(apic::TIMER), waits());
            let first = now(b).wrapping_add_signed(ahead);
            b.run(at, &[(1, value)]);
            let last = now(b).wrapping_add_signed(ahead);
            let [_, line, from, deadline] = places.map(|place| b.vcpu.private.regs[place]);
            assert!(
                (first..=last).contains(&deadline),
                "{value:#x}: {deadline} is not in {first}..={last}"
            );
            // On a full host the vCPU may nap for a lock as the program is translated, and that timer may come behind the nap.
            // The host tells units anew then, as they went by a time that is over. The row is about the write alone.
            if !waits && percpu::taken(apic::TIMER) == taken {
                break [line, from];
            }
        };
        // Only the host writes these.
        assert_eq!(
            (line_then, from_then) != (line, from),
            asks,
            "{value:#x}, line {line}, from {from}"
        );
    }
    // The timer's interrupt comes as soon as the vCPU is in ARM code, with a write that needs no host. What units went by is gone with it.
    for (place, value) in places.into_iter().zip([0b11, 0, 0, 0]) {
        b.vcpu.private.regs[place] = value;
    }
    apic::timer_waits();
    b.run(at, &[(1, 0x4000_0000)]);
    let [.., from, _] = places.map(|place| b.vcpu.private.regs[place]);
    assert_ne!(from, 0, "units go by a timer that has come");
    (b.vcpu.shown.cntvct_mul, b.vcpu.shown.cntvct_offset) = counter;
    for (place, before) in places.into_iter().zip(before) {
        b.vcpu.private.regs[place] = before;
    }
}

/// A write of DAIF has the host look for an interrupt if one may wait, but only if it lets one in.
fn let_in(b: &mut Bench) {
    const MASKED: u64 = 0xf << 6;
    let (at, pstate) = (own(b.number), el1::Place::Pstate as usize);
    let before = b.vcpu.private.regs[pstate];
    for (word, value, looks) in [
        (msr_daifset(3), 0, false),
        // SError and the debugger's.
        (msr_daifclr(12), 0, false),
        (msr_daifclr(2), 0, true),
        (msr_daifclr(1), 0, true),
        (msr_daifclr(15), 0, true),
        (msr(SysReg::DAIF, 1), 3 << 6, false),
        (msr(SysReg::DAIF, 1), !0, false),
        (msr(SysReg::DAIF, 1), !(1 << 6), true),
        (msr(SysReg::DAIF, 1), !(1 << 7), true),
        (msr(SysReg::DAIF, 1), 0, true),
    ] {
        load(at, &[word, svc(WELL)]);
        b.vcpu.private.regs[pstate] = before | MASKED;
        b.vcpu.private.pending = el1::LOOK;
        b.run(at, &[(1, value)]);
        // Nothing waits, and whoever has looked knows it.
        let looked = b.vcpu.private.pending == 0;
        assert_eq!(looked, looks, "{word:#x} of {value:#x}");
    }
    b.vcpu.private.regs[pstate] = before;
    b.vcpu.private.pending = 0;
}

/// SCTLR_EL1 for a task that has other keys for its pointers is the unit's; what turns the MMU on is not.
fn control(b: &mut Bench) {
    const KEYS: u64 = 1 << 31 | 1 << 30 | 1 << 27 | 1 << 13;
    const NEVER: u64 = 1 << 10 | 1 << 60;
    let at = own(b.number);
    let program = [
        mrs(1, SysReg::SCTLR_EL1),
        msr(SysReg::SCTLR_EL1, 2),
        mrs(3, SysReg::SCTLR_EL1),
        msr(SysReg::SCTLR_EL1, 1),
        mrs(4, SysReg::SCTLR_EL1),
        svc(WELL),
    ];
    let sctlr = el1::Place::Sctlr as usize;
    let before = b.vcpu.private.regs[sctlr];
    load(at, &program);
    b.run(at, &[(2, before | KEYS | NEVER)]);
    let x = &b.vcpu.cpu.x;
    // What a CPU without some features has there reads as 1 once it has been written.
    let ones = x[4] & !before;
    assert_eq!([x[1], x[3]], [before, x[4] | KEYS]);
    assert_eq!(ones & (KEYS | NEVER | 1), 0);
    b.vcpu.private.regs[sctlr] = before;
}

/// XPACI and XPACD of anything, signed or not.
fn stripped(b: &mut Bench) {
    const ADDRESS: u64 = (1 << 47) - 1;
    let at = own(b.number);
    load(at, &[xpaci(1), xpacd(2), svc(WELL)]);
    let mut value: u64 = 0x9e37_79b9_7f4a_7c15;
    for round in 0..256 {
        value = value.wrapping_mul(0xd134_2543_de82_ef95).wrapping_add(1);
        let from = match round % 4 {
            // Those that are pointers already, and one bit away from it.
            0 => value & ADDRESS,
            1 => value | !ADDRESS,
            2 => value & ADDRESS | 1 << (47 + round / 4 % 17),
            _ => value,
        };
        b.run(at, &[(1, from), (2, from)]);
        let to = if from >> 55 & 1 != 0 {
            from | !ADDRESS
        } else {
            from & ADDRESS
        };
        assert_eq!(b.vcpu.cpu.x[1..3], [to, to], "{from:#x}");
    }
}

/// A DSB of a program and of a kernel finishes what waits for it, and the flags outlive it either way.
fn barriers(b: &mut Bench) {
    let at = own(b.number);
    // No other vCPU may be using what a TLBI drops, or one may be. An IC always leaves its DSB something.
    let others = u64::from(start::boot().cpus > 1);
    for (el, maintenance, left) in [
        (El::El0, ic_ivau(6), 1..=1),
        (El::El1, TLBI_VAAE1IS | 2, 0..=others),
        (El::El1, ic_ivau(6), 1..=1),
    ] {
        b.el = el;
        let mut waits = |program: &[u32]| {
            load(at, program);
            b.run(at, &[(0, 5), (1, 5), (2, 0), (6, at)]);
            let x = &b.vcpu.cpu.x;
            (x[3], x[4], b.vcpu.shown.unfinished)
        };
        waits(&[movz(3, 0, 0), movz(4, 0, 0), maintenance, svc(WELL)]);
        let (x3, x4, unfinished) = waits(&[svc(WELL)]);
        assert_eq!((x3, x4), (0, 0));
        assert!(left.contains(&unfinished), "{unfinished}, not {left:?}");
        let compares = [
            CMP_X0_X1,
            DSB_ISH,
            CSET_X3_EQ,
            DSB_ISH,
            CSET_X4_EQ,
            svc(WELL),
        ];
        assert_eq!(waits(&compares), (1, 1, 0));
    }
}

/// Calls to the firmware leave all registers and flags as [`psci::hvc`] does, whether the unit answers them or
/// the host, and wherever an interrupt comes in between.
fn firmware(b: &mut Bench) {
    let at = own(b.number);
    load(at, &[CMP_X0_X1, HVC, CSET_X3_EQ, svc(WELL)]);
    let keys = (0xc100_0000..=0xc100_0007).chain([0xc100_00f0]);
    // The function's number is in W0.
    let wide = [0xc100_0003 | 1 << 63, 0xc100_0001 | 1 << 32];
    let others = [0, 0x4100_0003, 0x8000_0000, 0x8400_0000, 0x8300_ff01];
    for function in keys.chain(wide).chain(others) {
        for equal in [true, false] {
            for round in 0..rounds(20) {
                let mut registers = [(0, 0); 31];
                for (n, (at, value)) in registers.iter_mut().enumerate() {
                    (*at, *value) = (n, !(n as u64) << 7 | round);
                }
                registers[0].1 = function;
                if equal {
                    registers[1].1 = function;
                }
                apic::deadline(x86::rdtsc() + round * 200);
                b.run(at, &registers);
                let mut long = copy(b.vcpu);
                long.cpu.x = registers.map(|(_, value)| value);
                let _ = psci::hvc(&mut long, 0, gic::Numbering::By16, &[]);
                long.cpu.x[3] = equal.into();
                assert_eq!(b.vcpu.cpu.x, long.cpu.x, "{function:#x}");
            }
        }
    }
}

/// An interrupt that came on the way out of EL1's code is told of before a program runs on.
fn noted(b: &mut Bench) {
    let way = &percpu::me().way;
    // The programs after this go on with the vCPU as it is.
    let mut vcpu = copy(b.vcpu);
    vcpu.private.ctx = Ctx::EL1;
    vcpu.private.regs[el1::Place::Spsr as usize] = 0;
    way.note();
    assert!(way::eret_leaves(&mut vcpu, &mut b.host, false));
    assert!(way.take_noted(), "nobody has been told");
    // Nor when it is the one instruction that was to run, as the runtime wants to go on after it.
    assert!(way::eret_leaves(&mut vcpu, &mut b.host, true));
    assert_eq!(El::of(vcpu.private.ctx), El::El1);
    // Nor does one run before the host has changed the page tables that a unit wrote of.
    vcpu.private.switched = 1;
    assert!(!leaves_by_itself(b, &mut vcpu), "this took the long way");
    assert_eq!(vcpu.private.switched, 0);
    assert_eq!(El::of(vcpu.private.ctx), El::El0);
}

/// [`way::eret_leaves`], and once more each time that another vCPU wanted something just before: for that it goes the long way, as
/// [`noted`] has it, before it looks at anything else.
fn leaves_by_itself(b: &mut Bench, vcpu: &mut Vcpu) -> bool {
    let way = &percpu::me().way;
    let mut is_asked = false;
    let leaves = loop {
        let leaves = way::eret_leaves(vcpu, &mut b.host, false);
        if !leaves || !way.take_noted() {
            break leaves;
        }
        is_asked = true;
    };
    // The next program is told of it.
    if is_asked {
        way.note();
    }
    leaves
}

/// A kernel may change the page tables and go back to a program that is between its `ic ivau` and its `dsb`, with the program's vector
/// registers in the CPU all the while. What was named is compared then, and by the CPU's SHA-256 where that is of more than a few words.
fn vectors(b: &mut Bench) {
    let el = core::mem::replace(&mut b.el, El::El0);
    let at = own(b.number);
    let function_at = at + ARM_PAGE;
    let program = [
        bl((ARM_PAGE / 4) as i32),
        ic_ivau(3),
        svc(WELL),
        DSB_ISH,
        svc(WELL),
    ];
    load(at, &program);
    let mut function = [add(1, 1, 1); 24];
    function[23] = RET;
    load(function_at, &function);
    b.run(b.base + at, &[(1, 0), (3, b.base + function_at)]);
    assert_eq!(b.vcpu.cpu.x[1], 23);
    assert!(b.host.has_named(), "nothing is left to compare");
    let mut vcpu = copy(b.vcpu);
    vcpu.private.ctx = Ctx::EL1;
    vcpu.private.regs[el1::Place::Spsr as usize] = 0;
    vcpu.private.switched = 1;
    let its = core::array::from_fn(|n| [n as u128 + 1, !(n as u128)]);
    let before = x86::vectors();
    x86::set_vectors(&its);
    let leaves = leaves_by_itself(b, &mut vcpu);
    let now = x86::vectors();
    x86::set_vectors(&before);
    assert!(!leaves, "this took the long way");
    assert!(!b.host.has_named(), "nothing was compared");
    assert_eq!(now, its);
    // The `dsb` for that.
    b.run(b.base + at + 12, &[]);
    b.el = el;
}

/// An interrupt that comes in the middle of an instruction and is not taken has that instruction start again: it may have asked
/// whether one waits, or when the timer comes, and be about to go by the answer. All there are for a system register or a field of
/// PSTATE are tried, stopped at each byte of their code.
fn asked_again(b: &mut Bench) {
    /// A read and a write of each register, and then a write of 2 and of 15 to each field.
    const WORDS: u32 = 2 << 14 | 2 << 6;
    let word = |n: u32| match n.checked_sub(2 << 14) {
        None => 0xd518_0001 | n >> 1 << 5 | (n & 1) << 21,
        Some(n) => 0xd500_401f | (n >> 1 & 7) << 5 | n >> 4 << 16 | [2, 15][n as usize & 1] << 8,
    };
    /// So many are in one unit at most.
    const MOST: u32 = 40;
    let (at, pstate) = (own(b.number), el1::Place::Pstate as usize);
    let must = [
        msr_daifclr(2),
        msr(SysReg::DAIF, 1),
        msr(SysReg::CNTV_TVAL_EL0, 1),
    ];
    let (mut found, mut all) = ([false; 3], 0);
    let hook = &percpu::me().hook;
    let mut vcpu = copy(b.vcpu);
    vcpu.private.ctx = Ctx::EL1;
    let before = vcpu.private.regs[pstate];
    let mut first = 0;
    while first < WORDS {
        let its = first..WORDS.min(first + MOST);
        let program = [ldr(2, 3, 0)].into_iter().chain(its.map(word));
        load(at, &program.chain([svc(WRONG)]).collect::<Vec<u32>>());
        hook.set(Some(note_fault));
        // More bits than an address has.
        assert_eq!(b.start(b.base + at, &[(3, 1 << 54)]), Stopped::Left);
        hook.set(None);
        // None of them is ever done.
        // SAFETY: this vCPU has just left that unit.
        let mut row = unsafe { host::cache().origin(FAULT[b.number as usize].load(Relaxed)) };
        // One that ends the unit is not looked at.
        let mut last = first;
        // SAFETY: the same.
        while let Some(now) = row.and_then(|row| unsafe { host::cache().behind(&row) }) {
            // SAFETY: the same.
            let Some(next) = (unsafe { host::cache().behind(&now) }) else {
                break;
            };
            let of = first + (now.pc - b.base - at) as u32 / 4 - 1;
            let again = stopped_everywhere(b, &mut vcpu, before, (now.start, next.start));
            all += u32::from(again);
            if again && all == 1 {
                leaves_the_sum(b, &mut vcpu, now.start);
            }
            for (_, found) in must
                .iter()
                .zip(&mut found)
                .filter(|(it, _)| **it == word(of))
            {
                *found |= again;
            }
            last = last.max(of);
            row = Some(now);
        }
        first = last + 1;
    }
    vcpu.private.regs[pstate] = before;
    assert!(
        found == [true; 3] && all > 40,
        "{found:?}, and {all} in all"
    );
    let asked = ASKED.load(Relaxed);
    if asked != 0 {
        log::log!("another vCPU wanted something {asked} times as an interrupt came");
    }
}

/// An interrupt that comes at the start of a row leaves the sum of the counts to others, though it is due: that takes locks, and a
/// wait for one could let the next interrupt in, which would write over the registers of this one.
fn leaves_the_sum(b: &mut Bench, vcpu: &mut Vcpu, from: u64) {
    vcpu.private.pending = 0;
    b.host.alone = false;
    let told = counts::told();
    counts::make_due();
    let on = comes_at(b, vcpu, from);
    b.host.alone = true;
    assert_eq!(on, Some(from));
    assert_eq!(
        counts::told(),
        told,
        "an interrupt's handler has told a sum"
    );
}

/// Of the vCPU's marks: another one wants something.
const REQUEST: u32 = 1 << (apic::REQUEST - 0xe0);
/// That there is something in the ARM interrupt controller.
const LOOK: u32 = 1 << (apic::LOOK - 0xe0);
/// How often another vCPU wanted something just as [`comes_at`] had an interrupt come.
static ASKED: AtomicU32 = AtomicU32::new(0);

/// [`way::interrupt_goes_on`], and once more each time that another vCPU wanted something just then: for that this one leaves the
/// unit before it looks at anything else.
fn comes_at(b: &mut Bench, vcpu: &mut Vcpu, rip: u64) -> Option<u64> {
    let percpu::PerCpu { marks, way, .. } = percpu::me();
    loop {
        let on = way::interrupt_goes_on(vcpu, &mut b.host, rip);
        // One that came outside of a unit was noted as well, and keeps the vCPU out until it has been told of it.
        let is_noted = way.take_noted();
        if on.is_some() || !is_noted && marks.get() & REQUEST == 0 {
            return on;
        }
        marks.set(0);
        ASKED.fetch_add(1, Relaxed);
    }
}

/// Has an interrupt that is kept out come at each byte of a row's code, and the vCPU go on at its start or not in the unit. Whether
/// it went there from its middle.
fn stopped_everywhere(b: &mut Bench, vcpu: &mut Vcpu, pstate: u64, (from, to): (u64, u64)) -> bool {
    let mut again = false;
    b.host.alone = false;
    for rip in from..to {
        vcpu.private.regs[el1::Place::Pstate as usize] = pstate | 0xf << 6;
        vcpu.private.pending = 0;
        let on = comes_at(b, vcpu, rip);
        assert_eq!(vcpu.private.pending, el1::LOOK);
        assert!(
            on.is_none_or(|on| on == from),
            "an instruction goes on in its middle"
        );
        again |= on.is_some() && rip != from;
    }
    // A device's memory is elsewhere now, and the next access may be to it.
    b.host.plain_changes = !b.host.plain_changes;
    let on = comes_at(b, vcpu, from);
    b.host.plain_changes = !b.host.plain_changes;
    assert_eq!((on, percpu::me().marks.replace(0) & LOOK), (None, LOOK));
    // Nor does it look, or go on in the unit, while another vCPU wants something.
    vcpu.private.pending = 0;
    percpu::me().mark(apic::REQUEST);
    let on = way::interrupt_goes_on(vcpu, &mut b.host, from);
    assert_eq!((on, vcpu.private.pending), (None, 0));
    assert_eq!(percpu::me().marks.replace(0) & LOOK, LOOK);
    // Told of that, it does. This one is no other vCPU's.
    percpu::me().mark(apic::REQUEST);
    percpu::me().way.note();
    comes_at(b, vcpu, from);
    ASKED.fetch_sub(1, Relaxed);
    assert_eq!(vcpu.private.pending, el1::LOOK);
    percpu::me().marks.set(0);
    b.host.alone = true;
    again
}

/// Where each vCPU's last exception was.
static FAULT: [AtomicU64; abi::MAX_CPUS as usize] =
    [const { AtomicU64::new(0) }; abi::MAX_CPUS as usize];

fn note_fault(f: &mut traps::Frame) -> bool {
    FAULT[percpu::me().number as usize].store(f.rip, Relaxed);
    false
}

/// A fault that is sent to the ARM vector by the CPU's own keeps where the program's return stack is.
/// Where the load is comes from a fault it makes: what a lookup table gives for an address may be the page's gate, which only
/// asks for the mark, and not the unit.
fn kept(b: &mut Bench) {
    let el = core::mem::replace(&mut b.el, El::El0);
    // Each vCPU's has its own place in the lookup table.
    let at = own(b.number) + u64::from(b.number) * 64;
    load(at, &[ldr(2, 3, 0), svc(WRONG)]);
    let (pc, hook) = (b.base + at, &percpu::me().hook);
    // More bits than an address has.
    let far = 1 << 54;
    let faulted = |b: &mut Bench| {
        hook.set(Some(note_fault));
        assert_eq!(b.start(pc, &[(3, far)]), Stopped::Left);
        hook.set(None);
        copy(b.vcpu)
    };
    // An interrupt that came meanwhile is told of before the program runs on, which may be for long.
    for noted in [false, true, false] {
        // The cache leaves the lookup table as it is while another vCPU has the lock.
        let mut goes = (0..100).map(|_| way::goes_there(&mut faulted(b), pc, noted));
        assert_eq!(goes.any(|goes| goes), !noted);
        let mut goes = (0..100).map(|_| way::resumes(noted));
        assert_eq!(goes.any(|goes| goes), !noted);
    }
    // The short way is not for a vCPU that an interrupt has come for on the way here, so that one tries again.
    let (vcpu, deeper) = loop {
        let mut vcpu = faulted(b);
        let rip = FAULT[b.number as usize].load(Relaxed);
        let deeper = vcpu.private.ready[0].returns - 48;
        percpu::me().way.take_noted();
        b.host.alone = false;
        let short = way::fault_is_short(&mut vcpu, &mut b.host, (rip, deeper), far);
        b.host.alone = true;
        if short {
            break (vcpu, deeper);
        }
        assert!(percpu::me().way.take_noted());
    };
    b.el = el;
    assert_eq!(El::of(vcpu.private.ctx), El::El1);
    assert_eq!(vcpu.private.ready[0].returns, deeper);
}

/// The log's line of each minute comes from a vCPU as well that never rests, and is the only one.
fn minute(b: &mut Bench) {
    let at = own(b.number);
    load(at, &[sub(0, 0, 1), cbnz(0, -1), svc(WELL)]);
    // If nobody has looked yet, this only notes the time.
    minute::look();
    let began = minute::began();
    minute::SHORT.store(true, Relaxed);
    minute::look_soon();
    apic::deadline(x86::rdtsc() + 100_000);
    b.run(at, &[(0, 1_000_000)]);
    assert_ne!(minute::began(), began, "nobody has looked");
    // Without an interrupt here, as in a loop that has them off, the monitor's own vCPU does, a second later. It is told once that there
    // is less to wait for than it thought as it fell asleep.
    if start::boot().own_cpus != 0 {
        apic::deadline(0);
        let (began, since) = (minute::began(), x86::rdtsc());
        apic::send(start::boot().cpus, apic::LOOK);
        while minute::began() == began {
            b.run(at, &[(0, 1_000_000)]);
            let waited = x86::rdtsc() - since;
            assert!(waited < 10 * start::boot().tsc_hz, "nobody has looked");
        }
    }
    minute::SHORT.store(false, Relaxed);
}

/// A loop over a call and a return, in one unit or several.
fn calls(b: &mut Bench) {
    let at = own(b.number);
    let program = [
        bl(4),
        sub(0, 0, 1),
        cbnz(0, -2),
        svc(WELL),
        add(1, 1, 3), // the function
        RET,
    ];
    load(at, &program);
    // Interrupts come along the way.
    apic::deadline(x86::rdtsc() + 100_000);
    b.run(b.base + at, &[(0, 50_000), (1, 0)]);
    assert_eq!(b.vcpu.cpu.x[1], 150_000);
    assert_eq!(b.vcpu.cpu.x[30], b.base + at + 4);
}

/// More calls inside one another than the return stack holds.
fn recursion(b: &mut Bench) {
    const DEPTH: u64 = 10_000;
    let at = own(b.number);
    let program = [
        bl(2),
        svc(WELL),
        cbz(0, 8), // the function, with a stack of its own in x9
        str(30, 9, 0),
        add(9, 9, 8),
        sub(0, 0, 1),
        bl(-4),
        sub(9, 9, 8),
        ldr(30, 9, 0),
        add(1, 1, 1),
        RET,
        RET,
    ];
    load(at, &program);
    let stack = b.base + at + 2 * ARM_PAGE;
    b.run(b.base + at, &[(0, DEPTH), (1, 0), (9, stack)]);
    assert_eq!((b.vcpu.cpu.x[1], b.vcpu.cpu.x[9]), (DEPTH, stack));
}

/// A function that returns `n`.
fn function(n: u32) -> [u32; 2] {
    [movz(1, n, 0), RET]
}

/// Each vCPU changes a function of its own again and again, and runs what it has written. All wait
/// for one another, all the time.
fn own_code(b: &mut Bench) {
    let times = rounds(100);
    let at = own(b.number);
    let function_at = at + ARM_PAGE;
    let to_function = (ARM_PAGE / 4) as i32;
    let program = [
        add(2, 2, 1 << 5),
        str_w(2, 3),
        ic_ivau(3),
        DSB_ISH,
        ISB,
        bl(to_function - 5),
        add(4, 4, 1),
        sub_reg(5, 1, 4),
        cbnz(5, 4),
        sub(0, 0, 1),
        cbnz(0, -10),
        svc(WELL),
        svc(WRONG),
    ];
    load(at, &program);
    load(function_at, &function(0));
    let word = u64::from(function(0)[0]);
    b.run(
        b.base + at,
        &[(0, times), (2, word), (3, b.base + function_at), (4, 0)],
    );
    assert_eq!(b.vcpu.cpu.x[1], times);
}

/// One vCPU changes a function that all others run, and tells which one it is once the `dsb` is done.
/// Nobody may run an older one after that. The others begin in a loop inside one unit, which only an
/// interrupt ends.
fn shared_code(b: &mut Bench) {
    const TIMES: u64 = 100;
    let at = shared();
    let (function_at, told_at) = (at + ARM_PAGE, at + 2 * ARM_PAGE);
    let to_function = (ARM_PAGE / 4) as i32;
    let writer = [
        add(2, 2, 1 << 5),
        str_w(2, 3),
        ic_ivau(3),
        DSB_ISH,
        ISB,
        add(4, 4, 1),
        str(4, 6, 0),
        sub(0, 0, 1),
        cbnz(0, -8),
        svc(WELL),
    ];
    const READER: i32 = 32;
    let reader = [
        ldr(7, 6, 0),
        cbz(7, -1),
        ldr(7, 6, 0), // from here on, again and again
        bl(to_function - READER - 3),
        sub_reg(8, 1, 7),
        sign(8, 8),
        cbnz(8, 4),
        sub_reg(8, 7, 9),
        cbnz(8, -6),
        svc(WELL),
        svc(WRONG),
    ];
    let reader_at = at + READER as u64 * 4;
    if b.number == 0 {
        load(at, &writer);
        load(reader_at, &reader);
        load(function_at, &function(0));
        load(told_at, &[0, 0]);
    }
    meet();
    if b.number == 0 {
        let word = u64::from(function(0)[0]);
        b.run(
            b.base + at,
            &[
                (0, TIMES),
                (2, word),
                (3, b.base + function_at),
                (4, 0),
                (6, b.base + told_at),
            ],
        );
    } else {
        b.run(
            b.base + reader_at,
            &[(1, 0), (6, b.base + told_at), (9, TIMES)],
        );
        assert_eq!(b.vcpu.cpu.x[1], TIMES);
    }
}

/// A vCPU that sleeps holds nobody up, and an interrupt wakes it. The first one changes code
/// meanwhile, and so waits for all that are awake.
fn sleepers(b: &mut Bench) {
    if b.number == 0 {
        own_code(b);
        return;
    }
    let at = own(b.number);
    load(at, &[WFI, add(1, 1, 1), svc(WELL)]);
    apic::ticks(true);
    b.run(b.base + at, &[(1, 5)]);
    apic::ticks(false);
    assert_eq!(b.vcpu.cpu.x[1], 6);
}
