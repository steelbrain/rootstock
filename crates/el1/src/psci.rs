//! PSCI, by which a kernel switches CPUs and the machine on and off: `hvc #0`, with the function's number
//! in W0 and its arguments behind it (Arm's DEN0022, version 1.1, and the call convention DEN0028).
//!
//! macOS calls two more services the same way. One sets the keys of pointer signatures, as a virtual
//! machine of Apple's gives a kernel none of its own: signatures are not checked here, so there is nothing
//! to do, but the kernel stops for good if it is refused. The other is what Apple's hypervisor offers beside
//! that. The kernel asks whose service there is and which calls it has, and does without what is not there. Two of
//! them are here: a vCPU that has waited for a lock for a while sleeps, and who gives the lock to it wakes it
//! ([`Call::AwaitKick`], [`Call::Kick`]).

use core::ops::RangeInclusive;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};

use gic::Numbering;
use state::Vcpu;

use crate::Trap;
use crate::exception::raise;
use crate::place::at_el1;

/// What the caller does after `hvc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Call {
    /// The answer is in X0: on after the instruction.
    Done,
    /// It was undefined: on at this address, the vector's.
    Goto(u64),
    /// Vcpu `cpu` has its orders in its [`Power`]: wake it. The answer is in X0.
    Wake(usize),
    /// A vCPU was to start that is none of this machine's, by this number of the ARM system's for it, and X0 says so: on after the instruction. For the log:
    /// the system goes by a description of another machine, and may stop for good.
    NoCpu(u64),
    /// Wait as for `wfi`, then go on after the instruction. The answer is in X0.
    Suspend,
    /// This vCPU stops. Once nobody can meet it any more, [`Power::set_off`], then wait for
    /// [`Power::orders`].
    Off,
    SystemOff,
    SystemReset,
    /// The machine sleeps: this vCPU, the only one that is on, waits as for `wfi`. Then it starts anew
    /// by [`crate::reset`], with these.
    SystemSuspend {
        entry: u64,
        context: u64,
    },
    /// Wait for a [`Call::Kick`] of this vCPU, also one that came before, or for an interrupt that it would take. It may end at any
    /// other time too: the kernel looks at its lock again. The answer is in X0.
    AwaitKick,
    /// Wake vCPU `cpu` from [`Call::AwaitKick`], or its next one ends at once. The answer is in X0.
    Kick(usize),
    /// It asks for a function of the hypervisor's own service, and X0 says that there is none, as is meant: on after
    /// the instruction. For the log.
    NotOffered(u32),
    /// There is no such function, and X0 says so: on after the instruction. For the log.
    Unknown(u32),
}

const SUCCESS: u64 = 0;
const NOT_SUPPORTED: u64 = -1i64 as u64;
const INVALID_PARAMETERS: u64 = -2i64 as u64;
const DENIED: u64 = -3i64 as u64;
const ALREADY_ON: u64 = -4i64 as u64;
const ON_PENDING: u64 = -5i64 as u64;
const INVALID_ADDRESS: u64 = -9i64 as u64;

/// 64-bit forms have this bit; those of the 32-bit ones use the low halves of their arguments.
const WIDE: u32 = 1 << 30;
const VERSION: u32 = 0x8400_0000;
const CPU_SUSPEND: u32 = 0x8400_0001;
const CPU_OFF: u32 = 0x8400_0002;
const CPU_ON: u32 = 0x8400_0003;
const AFFINITY_INFO: u32 = 0x8400_0004;
const MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
const SYSTEM_OFF: u32 = 0x8400_0008;
const SYSTEM_RESET: u32 = 0x8400_0009;
const FEATURES: u32 = 0x8400_000a;
const SYSTEM_SUSPEND: u32 = 0x8400_000e;
/// The call convention's own version, and whether there is one of its functions.
const SMCCC_VERSION: u32 = 0x8000_0000;
const SMCCC_FEATURES: u32 = 0x8000_0001;

/// The calls by which a macOS kernel sets its keys: to what they are at the start, the two pairs of
/// both levels, what EL0's differ by (two forms), PACGA's, and one that does nothing. The answer is 0, and
/// the kernel counts on its arguments staying as they are.
const KEYS: [u32; 7] = [
    0xc100_0000,
    0xc100_0002,
    0xc100_0003,
    0xc100_0004,
    0xc100_0005,
    0xc100_0006,
    0xc100_00f0,
];
/// Those of them that a kernel calls at each switch between programs, and their neighbours: one start of macOS made 297,819
/// calls, all but 16 with the numbers 0xc100_0003 to 5. All there is to do is X0 = 0, so that a unit does it.
pub const OFTEN: RangeInclusive<u32> = 0xc100_0002..=0xc100_0006;
const _: () = {
    let mut at = 0;
    while at < 5 {
        assert!(KEYS[at + 1] == *OFTEN.start() + at as u32);
        at += 1;
    }
    assert!(KEYS[at] == *OFTEN.end());
};
/// Asks which keys there are at the start: in X1 to X3 that of the A pair, of the B pair, and of EL0. The
/// kernel gives them to its own first task and to programs that have no keys of their own.
const DEFAULT_KEYS: u32 = 0xc100_0001;

/// The questions about a hypervisor's own service: whose it is, its revision, and whether it has a function.
const OWNER: u32 = 0x8300_ff01;
const REVISION: u32 = 0x8300_ff03;
const HAS: u32 = 0x8300_feff;
/// The name that a macOS kernel knows such a service by, in W0 to W3. It calls no function of another one's.
const NAME: [u64; 4] = [0x9cbb_6ebb, 0x9dc9_d679, 0xaa62_4e1f, 0x3b87_8185];
/// Waits for a lock, whose holder then kicks the vCPU with the affinity in X1.
const AWAIT_KICK: u32 = 0xc300_0005;
const KICK: u32 = 0xc300_0006;

/// Whether a vCPU runs, for all of them to see, and where it is to start.
#[derive(Debug)]
pub struct Power {
    state: AtomicU32,
    entry: AtomicU64,
    context: AtomicU64,
}

/// What a [`Power`] says while nobody is at it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switch {
    Off,
    On,
    /// It is to start there, with this in X0, and hasn't yet.
    Ordered {
        entry: u64,
        context: u64,
    },
}

const OFF: u32 = 0;
/// Somebody is writing the orders.
const CLAIMED: u32 = 1;
const ORDERED: u32 = 2;
const ON: u32 = 3;

impl Power {
    /// Of the vCPU that the machine starts with, or of another.
    #[must_use]
    pub const fn new(on: bool) -> Power {
        Power {
            state: AtomicU32::new(if on { ON } else { OFF }),
            entry: AtomicU64::new(0),
            context: AtomicU64::new(0),
        }
    }

    /// For the vCPU itself, while it is off: the address to start at and its X0, for [`crate::reset`]. From
    /// then on it counts as on.
    pub fn orders(&self) -> Option<(u64, u64)> {
        if self.state.load(SeqCst) != ORDERED {
            return None;
        }
        let orders = (self.entry.load(SeqCst), self.context.load(SeqCst));
        self.state.store(ON, SeqCst);
        Some(orders)
    }

    /// Whether the vCPU runs.
    #[must_use]
    pub fn is_on(&self) -> bool {
        self.state.load(SeqCst) == ON
    }

    /// The vCPU itself is off, and can be switched on again.
    pub fn set_off(&self) {
        self.state.store(OFF, SeqCst);
    }

    /// For a machine all of whose vCPUs stand still between two instructions, where no order is half given.
    #[must_use]
    pub fn get(&self) -> Switch {
        match self.state.load(SeqCst) {
            ON => Switch::On,
            ORDERED => Switch::Ordered {
                entry: self.entry.load(SeqCst),
                context: self.context.load(SeqCst),
            },
            _ => Switch::Off,
        }
    }

    /// The other way round, for one that nobody uses yet but its vCPU, which may wait for it.
    pub fn set(&self, switch: Switch) {
        let state = match switch {
            Switch::Off => OFF,
            Switch::On => ON,
            Switch::Ordered { entry, context } => {
                self.entry.store(entry, SeqCst);
                self.context.store(context, SeqCst);
                ORDERED
            }
        };
        self.state.store(state, SeqCst);
    }

    fn order(&self, entry: u64, context: u64) -> Result<(), u64> {
        match self.state.compare_exchange(OFF, CLAIMED, SeqCst, SeqCst) {
            Ok(_) => {}
            Err(ON) => return Err(ALREADY_ON),
            Err(_) => return Err(ON_PENDING),
        }
        self.entry.store(entry, SeqCst);
        self.context.store(context, SeqCst);
        self.state.store(ORDERED, SeqCst);
        Ok(())
    }

    /// As AFFINITY_INFO gives it.
    fn info(&self) -> u64 {
        match self.state.load(SeqCst) {
            ON => 0,
            OFF => 1,
            _ => 2,
        }
    }
}

/// `HVC` with its immediate. `power` has one for each vCPU, and the system knows them by this numbering.
pub fn hvc(vcpu: &mut Vcpu, immediate: u16, numbering: Numbering, power: &[Power]) -> Call {
    let number = |mpidr| number(mpidr, numbering, power.len());
    if !at_el1(vcpu) || immediate != 0 {
        let word = 0xd400_0002 | u32::from(immediate) << 5;
        return Call::Goto(raise(vcpu, Trap::Undefined(word)));
    }
    let function = vcpu.cpu.x[0] as u32;
    let [_, first, second, third, ..] = vcpu.cpu.x;
    let narrow = |x: u64| {
        if function & WIDE == 0 {
            x & 0xffff_ffff
        } else {
            x
        }
    };
    let [first, second, third] = [first, second, third].map(narrow);
    let mut call = Call::Done;
    vcpu.cpu.x[0] = match base(function) {
        Some(VERSION | SMCCC_VERSION) => 1 << 16 | 1,
        Some(CPU_SUSPEND) => {
            // A CPU that is woken before it was powered down goes on behind the call, and so ours
            // always does.
            call = Call::Suspend;
            SUCCESS
        }
        Some(CPU_OFF) => {
            call = Call::Off;
            // Never seen: the vCPU starts anew.
            SUCCESS
        }
        Some(CPU_ON) => match number(first) {
            None => {
                call = Call::NoCpu(first);
                INVALID_PARAMETERS
            }
            Some(_) if !second.is_multiple_of(4) => INVALID_ADDRESS,
            Some(cpu) => match power[cpu].order(second, third) {
                Ok(()) => {
                    call = Call::Wake(cpu);
                    SUCCESS
                }
                Err(error) => error,
            },
        },
        // Of one vCPU, not of a group of them.
        Some(AFFINITY_INFO) => match number(first) {
            Some(cpu) if second == 0 => power[cpu].info(),
            _ => INVALID_PARAMETERS,
        },
        // There is no trusted system that would have to move.
        Some(MIGRATE_INFO_TYPE) => 2,
        Some(SYSTEM_OFF) => {
            call = Call::SystemOff;
            SUCCESS
        }
        Some(SYSTEM_RESET) => {
            call = Call::SystemReset;
            SUCCESS
        }
        Some(SYSTEM_SUSPEND) => {
            let on = power.iter().filter(|power| power.info() != 1).count();
            if !first.is_multiple_of(4) {
                INVALID_ADDRESS
            } else if on != 1 {
                DENIED
            } else {
                call = Call::SystemSuspend {
                    entry: first,
                    context: second,
                };
                // Never seen, as above.
                SUCCESS
            }
        }
        // Each is there for its own specification's functions, and tells of the other's as well.
        Some(FEATURES | SMCCC_FEATURES) => {
            if base(first as u32).is_some() {
                SUCCESS
            } else {
                NOT_SUPPORTED
            }
        }
        _ if KEYS.contains(&function) => SUCCESS,
        _ if function == DEFAULT_KEYS => {
            // Any will do.
            vcpu.cpu.x[1..=3].fill(0);
            SUCCESS
        }
        _ if function == OWNER => {
            vcpu.cpu.x[1..=3].copy_from_slice(&NAME[1..]);
            NAME[0]
        }
        _ if function == REVISION => {
            vcpu.cpu.x[1] = 0;
            1
        }
        _ if function == HAS => {
            if matches!(first as u32, AWAIT_KICK | KICK) {
                SUCCESS
            } else {
                call = Call::NotOffered(first as u32);
                NOT_SUPPORTED
            }
        }
        _ if function == AWAIT_KICK => {
            call = Call::AwaitKick;
            SUCCESS
        }
        _ if function == KICK => match number(first) {
            Some(cpu) => {
                call = Call::Kick(cpu);
                SUCCESS
            }
            None => INVALID_PARAMETERS,
        },
        _ => {
            call = Call::Unknown(function);
            NOT_SUPPORTED
        }
    };
    call
}

/// The function without its 64-bit form's bit, if there is one with this number.
fn base(function: u32) -> Option<u32> {
    let narrow = function & !WIDE;
    match narrow {
        CPU_SUSPEND | CPU_ON | AFFINITY_INFO | SYSTEM_SUSPEND => Some(narrow),
        VERSION | CPU_OFF | MIGRATE_INFO_TYPE | SYSTEM_OFF | SYSTEM_RESET | FEATURES
        | SMCCC_VERSION | SMCCC_FEATURES => (function == narrow).then_some(narrow),
        _ => None,
    }
}

/// The vCPU that has this affinity, written as in MPIDR_EL1. The bits there that are no affinity don't
/// count.
fn number(mpidr: u64, numbering: Numbering, cpus: usize) -> Option<usize> {
    // Affinity 3 is in the upper half, and no vCPU has one.
    let affinity = u32::try_from(mpidr & 0xff_00ff_ffff).ok()?;
    numbering.vcpu(affinity, cpus)
}
