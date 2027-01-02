//! What a kernel sees of its CPU, by `el1` and `gic`, and the machine's interrupts and timer behind it.
//!
//! The machine's interrupts are masked while the monitor runs. One that ends guest code, or a sleep, is taken
//! in [`System::attend`].
use alloc::vec::Vec;
use core::fmt::Arguments;
use core::mem::offset_of;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use a64::SysReg;
use el1::psci::Power;
use el1::{Effect, Identity, Why, identity, timer};
use gic::{Frame, Gic, Kicks, Numbering, REDISTRIBUTOR_SIZE, Spi};
use inplace::Register;
use state::{Private, Vcpu};

use crate::lock::{Lock, Once};
use crate::memory::PAGE;
use crate::start::{self, CPUS};
use crate::{log, way};

/// The system's shared interrupts, from 32 on. It has the machine's own under the same numbers.
const SPIS: usize = 64;
/// The physical address width of `virt` on the CPUs we serve.
const PA_BITS: u32 = 40;

/// The machine's GICv2: its distributor and this vCPU's interface to it.
const HOST_GICD: u64 = 0x0800_0000;
const HOST_GICC: u64 = 0x0801_0000;
const ENABLE: u64 = HOST_GICD + 0x100;
const DISABLE: u64 = HOST_GICD + 0x180;
/// A bit for each interrupt that waits, a line that is high among them.
const PENDING: u64 = HOST_GICD + 0x200;
const TARGETS: u64 = HOST_GICD + 0x800;
const SEND: u64 = HOST_GICD + 0xf00;
const ACKNOWLEDGE: u64 = HOST_GICC + 0xc;
const END: u64 = HOST_GICC + 0x10;
/// The virtual timer's interrupt, and the one that vCPUs send each other.
const TIMER: u32 = 27;
const REQUEST: u32 = 0;

struct Shared {
    gic: Gic<'static>,
    identity: Identity,
    /// What the system's counter counts while the machine's counts one, times 2^64. 0: it is the machine's.
    pace: u64,
}

static SHARED: Once<Shared> = Once::new();
static GIC_CPUS: [gic::Cpu; CPUS] = [const { gic::Cpu::new() }; CPUS];
static GIC_SPIS: [Spi; SPIS] = [const { Spi::new() }; SPIS];
/// The shared interrupts' lines as the machine's controller told them last, and those that went up. A line
/// that is high is disabled there until the system is done with it, or it would come again at once.
static LEVEL: AtomicU64 = AtomicU64::new(0);
static RAISED: AtomicU64 = AtomicU64::new(0);
/// Only the first vCPU is on at the start.
static POWER: [Power; CPUS] = {
    let mut power = [const { Power::new(false) }; CPUS];
    power[0] = Power::new(true);
    power
};

/// Where the kernel's stubs find its registers: [`state::Private`] is the page behind the save area.
const fn in_private(offset: usize) -> u32 {
    (PAGE as usize + offset) as u32
}
const fn at_place(place: el1::Place) -> u32 {
    in_private(offset_of!(Private, regs) + 8 * place as usize)
}
pub(crate) const PSTATE: u32 = at_place(el1::Place::Pstate);
pub(crate) const INTERRUPTS: u32 = in_private(offset_of!(Private, pending));

/// What a stub of EL1 may do with a register. `None`: nothing.
pub(crate) fn register(register: SysReg) -> Option<Register> {
    match register {
        SysReg::CURRENTEL => return Some(Register::Is(1 << 2)),
        // At EL1 nothing forbids DC ZVA.
        SysReg::DCZID_EL0 => return Some(Register::Is(a64::ZVA_BYTES.ilog2() as u16 - 2)),
        SysReg::SP_EL0 => {
            let offset = at_place(el1::Place::SpEl0);
            return Some(Register::OtherStack { offset });
        }
        _ => {}
    }
    let plain = el1::plain(register)?;
    let offset = plain.offset.checked_sub(offset_of!(Vcpu, private))?;
    let alone = plain.asks == 0 && plain.ones == 0;
    Some(Register::At {
        offset: in_private(offset),
        writable: if alone { plain.writable } else { 0 },
    })
}

fn host_load(at: u64) -> u32 {
    // SAFETY: a register of the machine's interrupt controller, which is the monitor's.
    unsafe { way::load(start::at(at), 4) as u32 }
}

fn host_store(at: u64, value: u32) {
    // SAFETY: as above.
    unsafe { way::store(start::at(at), 4, value.into()) };
}

/// Makes the shared part, on the first vCPU.
pub(crate) fn make() {
    let cpus = start::boot().cpus as usize;
    let gic = Gic::new(&GIC_CPUS[..cpus], &GIC_SPIS)
        .unwrap_or_else(|bad| log::crash(format_args!("{bad}")));
    let (machine_hz, hz) = (way::read!("cntfrq_el0"), start::boot().counter_hz);
    assert!(
        hz <= machine_hz,
        "a counter of {hz} Hz from one of {machine_hz}"
    );
    let same = hz == 0 || hz == machine_hz;
    SHARED.set(Shared {
        gic,
        pace: if same {
            0
        } else {
            ((u128::from(hz) << 64) / u128::from(machine_hz)) as u64
        },
        identity: Identity {
            pa_bits: PA_BITS,
            wide: false,
            counter_hz: if same { machine_hz } else { hz },
            midr: identity::MIDR,
            // A page of a copy goes as a whole.
            code_line: 2048,
            absent: identity::Absent {
                pan: start::boot().pan == 0,
                uao: start::boot().pan == 0,
                lse2: start::boot().lse2 == 0,
                cryptography: true,
                halves: false,
            },
            numbering: Numbering::By16,
            before: None,
        },
    });
    // All shared interrupts to the first vCPU, and all of them on.
    for word in 0..SPIS as u64 / 4 {
        host_store(TARGETS + 32 + 4 * word, 0x0101_0101);
    }
    for word in 0..SPIS as u64 / 32 {
        host_store(ENABLE + 4 + 4 * word, !0);
    }
    host_store(HOST_GICD, 1);
}

pub(crate) fn identity() -> &'static Identity {
    &SHARED.get().identity
}

/// The registers that say how addresses are translated.
pub(crate) fn paging(vcpu: &Vcpu) -> mmu::Registers {
    el1::paging(vcpu, identity())
}

/// Each vCPU's switch.
pub(crate) fn power() -> &'static [Power] {
    &POWER[..start::boot().cpus as usize]
}

/// Interrupts vCPU `cpu`, to look at what waits for it.
pub(crate) fn wake(cpu: usize) {
    // SAFETY: a barrier: what it is to see is there before the interrupt.
    unsafe { core::arch::asm!("dsb ish", options(nostack, preserves_flags)) };
    host_store(SEND, 1 << (16 + cpu) | REQUEST);
}

/// One vCPU's.
pub(crate) struct System {
    pub(crate) number: usize,
}

impl System {
    /// This vCPU's, with its side of the machine's interrupt controller on.
    pub(crate) fn new() -> System {
        const PRIORITY_MASK: u64 = HOST_GICC + 4;
        host_store(ENABLE, 1 << TIMER | 1 << REQUEST);
        host_store(PRIORITY_MASK, 0xff);
        host_store(HOST_GICC, 1);
        System {
            number: start::number(),
        }
    }

    fn machine(&self) -> el1::Machine<'static> {
        let shared = SHARED.get();
        el1::Machine {
            identity: &shared.identity,
            gic: &shared.gic,
            number: self.number,
            now: now(),
        }
    }

    /// The vCPU starts at `pc`, with this in X0.
    pub(crate) fn start(&self, vcpu: &mut Vcpu, pc: u64, x0: u64) {
        let kicks = el1::reset(vcpu, &self.machine(), pc, x0);
        self.kick(vcpu, kicks);
        arm(None);
    }

    /// Takes what interrupted this vCPU, if anything did.
    pub(crate) fn attend(&self, vcpu: &mut Vcpu) {
        loop {
            let taken = host_load(ACKNOWLEDGE);
            match taken & 0x3ff {
                1020.. => return,
                REQUEST => vcpu.private.pending |= el1::LOOK,
                TIMER => arm(timer::update(vcpu, &self.machine())),
                interrupt @ 32.. => {
                    let spi = interrupt - 32;
                    host_store(
                        DISABLE + u64::from(interrupt / 32) * 4,
                        1 << (interrupt % 32),
                    );
                    LEVEL.fetch_or(1 << spi, Relaxed);
                    RAISED.fetch_or(1 << spi, Relaxed);
                    self.move_lines(vcpu);
                }
                other => log::crash(format_args!("interrupt {other} is nobody's")),
            }
            host_store(END, taken);
        }
    }

    fn move_lines(&self, vcpu: &mut Vcpu) {
        let kicks = SHARED.get().gic.move_lines(0, &LEVEL, &RAISED);
        self.kick(vcpu, kicks);
    }

    /// Asks the machine which of the lines that were high still are. The system has just ended an interrupt,
    /// so it may have seen to the device.
    fn look_at_lines(&self, vcpu: &mut Vcpu) {
        let level = LEVEL.load(Relaxed);
        let mut low = level;
        for word in 0..SPIS as u64 / 32 {
            if level >> (32 * word) as u32 != 0 {
                low &= !(u64::from(host_load(PENDING + 4 + 4 * word)) << (32 * word));
            }
        }
        if low == 0 {
            return;
        }
        LEVEL.fetch_and(!low, Relaxed);
        self.move_lines(vcpu);
        for word in 0..SPIS as u64 / 32 {
            host_store(ENABLE + 4 + 4 * word, (low >> (32 * word)) as u32);
        }
    }

    /// The vCPU goes on at `cpu.pc`, or takes an interrupt there first.
    pub(crate) fn interrupt(&self, vcpu: &mut Vcpu) {
        if el1::due(vcpu) {
            // The address is in `cpu.pc` as well.
            let _ = el1::interrupt(vcpu, &SHARED.get().gic, self.number);
        }
    }

    /// Whether there is what ends a `wfi`.
    pub(crate) fn wakes(&self, vcpu: &mut Vcpu) -> bool {
        el1::wakes(vcpu, &self.machine())
    }

    pub(crate) fn read(&self, vcpu: &mut Vcpu, register: SysReg) -> Option<u64> {
        let read = el1::read(vcpu, &self.machine(), register);
        read.map_err(|refused| self.missing(vcpu, refused)).ok()
    }

    /// `None`: undefined here. What is left to do is only [`Effect::Paging`].
    pub(crate) fn write(&self, vcpu: &mut Vcpu, register: SysReg, value: u64) -> Option<Effect> {
        let written = el1::write(vcpu, &self.machine(), register, value);
        let effect = written
            .map_err(|refused| self.missing(vcpu, refused))
            .ok()?;
        match effect {
            Effect::Deadline(at) => arm(at),
            Effect::Kicks(kicks) => self.kick(vcpu, kicks),
            Effect::Nothing | Effect::Reenter | Effect::Paging => {}
        }
        const ENDS: [SysReg; 3] = [
            SysReg::ICC_EOIR0_EL1,
            SysReg::ICC_EOIR1_EL1,
            SysReg::ICC_DIR_EL1,
        ];
        if ENDS.contains(&register) && LEVEL.load(Relaxed) != 0 {
            self.look_at_lines(vcpu);
        }
        Some(effect)
    }

    fn missing(&self, vcpu: &Vcpu, refused: el1::Refused) {
        if refused.why == Why::Missing {
            let key = Said::Register(refused.register, refused.write);
            let (number, pc) = (self.number, vcpu.cpu.pc);
            once(key, format_args!("vCPU {number} at {pc:#x}: {refused}"));
        }
    }

    fn kick(&self, vcpu: &mut Vcpu, kicks: Kicks) {
        if kicks.contains(self.number) {
            vcpu.private.pending |= el1::LOOK;
        }
        self.kick_others(kicks);
    }

    fn kick_others(&self, kicks: Kicks) {
        kicks
            .cpus()
            .filter(|&cpu| cpu != self.number)
            .for_each(wake);
    }
}

/// Whether stores of 16 bytes have to be made to be one step: the system is told that they are, and the CPU's own are not.
pub(crate) fn stores_whole() -> bool {
    const MMFR2: SysReg = SysReg::ID_AA64MMFR2_EL1;
    let has = |value: u64| value >> 32 & 0xf != 0;
    identity().read(MMFR2, 0).is_some_and(has) && !has(way::read!("s3_0_c0_c7_2"))
}

/// Whether the system can read the machine's counter for its own.
pub(crate) fn has_the_counter() -> bool {
    SHARED.get().pace == 0
}

/// The system's counter.
fn now() -> u64 {
    way::synchronize();
    let count = way::read!("cntvct_el0");
    match SHARED.get().pace {
        0 => count,
        pace => ((u128::from(count) * u128::from(pace)) >> 64) as u64,
    }
}

/// Has the machine's timer interrupt this vCPU when the system's counter gets to `at`.
fn arm(at: Option<u64>) {
    let at = match SHARED.get().pace {
        0 => at,
        pace => at.map(|at| {
            let count = (u128::from(at) << 64).div_ceil(u128::from(pace));
            u64::try_from(count).unwrap_or(u64::MAX)
        }),
    };
    const ON: u64 = 1;
    const OFF: u64 = 0;
    // SAFETY: the timer is the monitor's; the system's are `el1`'s.
    unsafe { way::write!("cntv_cval_el0", at.unwrap_or(u64::MAX)) };
    // SAFETY: as above.
    unsafe { way::write!("cntv_ctl_el0", if at.is_some() { ON } else { OFF }) };
    way::synchronize();
}

/// A read of the interrupt controller's memory; `None` if none of it is at `pa`.
pub(crate) fn load(pa: u64, bytes: usize) -> Option<u64> {
    let (frame, offset) = frame(pa)?;
    let read = SHARED.get().gic.read(frame, offset, bytes as u32);
    Some(read.unwrap_or_else(|refused| {
        let key = Said::Memory(pa, false);
        once(key, format_args!("{refused}: a read of {pa:#x}"));
        0
    }))
}

/// The same for a write. This vCPU is to look at the interrupt controller after it.
pub(crate) fn store(pa: u64, bytes: usize, value: u64) -> Option<()> {
    let (frame, offset) = frame(pa)?;
    match SHARED.get().gic.write(frame, offset, bytes as u32, value) {
        Ok(kicks) => {
            let number = start::number();
            System { number }.kick_others(kicks);
        }
        Err(refused) => {
            let key = Said::Memory(pa, true);
            once(key, format_args!("{refused}: {value:#x} to {pa:#x}"));
        }
    }
    Some(())
}

/// Whether the interrupt controller answers there.
pub(crate) fn has(pa: u64) -> bool {
    frame(pa).is_some()
}

fn frame(pa: u64) -> Option<(Frame, u32)> {
    const DISTRIBUTOR: u64 = 0x1_0000;
    let boot = start::boot();
    let redistributors = boot.cpus * u64::from(REDISTRIBUTOR_SIZE);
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
    Memory(u64, bool),
    Word(u32),
    Call(u32),
    /// Of a call that starts a vCPU.
    NoCpu(u64),
}

/// Writes a line to the log the first time there is something to say about `what`.
pub(crate) fn once(what: Said, text: Arguments) {
    /// A guest that goes through all there is does not fill the log.
    const MOST: usize = 100;
    static ALL: Lock<Vec<Said>> = Lock::new(Vec::new());
    let mut all = ALL.lock();
    if all.len() < MOST && !all.contains(&what) {
        all.push(what);
        drop(all);
        log::say(text);
    }
}
