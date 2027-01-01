//! Exceptions as values.
//!
//! [`tried!`] runs one instruction at EL1 and writes which exceptions it raised; [`tried_el0!`] does
//! so at EL0. A program that wants more puts a [`hook`] in the handler's place, or runs EL0 code
//! itself with [`enter`].
use core::cell::UnsafeCell;
use core::fmt;

use crate::start::{CPUS, enter_el0, number};

/// All registers at an exception, and those to go on with.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Frame {
    pub(crate) x: [u64; 31],
    /// SP_EL0.
    pub(crate) sp: u64,
    pub(crate) elr: u64,
    pub(crate) spsr: u64,
    pub(crate) esr: u64,
    pub(crate) far: u64,
    /// The vector's offset.
    pub(crate) vector: u64,
    /// PSTATE as the handler found it, in SPSR_EL1's form: the level, the masks, PAN and DIT.
    pub(crate) state: u64,
}

pub(crate) const SVC: u64 = 0x15;
const HVC: u64 = 0x16;
const ILLEGAL: u64 = 0x0e;
const FETCH_EL0: u64 = 0x20;
const FETCH: u64 = 0x21;
const PC_ALIGNMENT: u64 = 0x22;
/// SPSR_EL1.IL.
const IL: u64 = 1 << 20;
/// SPSR_EL1.BTYPE.
const BTYPE: u64 = 3 << 10;
/// The flags before each instruction tried, so that SPSR_EL1 shows them: Z and C.
pub(crate) const FLAGS: u64 = 0x6000_0000;
/// What ends EL0 code that raised nothing before.
pub(crate) const DONE: u64 = 0xfff;

impl Frame {
    /// ESR_EL1's exception class.
    pub(crate) fn class(&self) -> u64 {
        self.esr >> 26 & 0x3f
    }

    /// Whether FAR_EL1 says something: for aborts, watchpoints and a misaligned PC.
    fn has_address(&self) -> bool {
        match self.class() {
            FETCH_EL0 | FETCH | 0x24 | 0x25 => self.esr & 1 << 10 == 0,
            PC_ALIGNMENT | 0x34 | 0x35 => true,
            _ => false,
        }
    }
}

type Hook = fn(&mut Frame);
const KEPT: usize = 4;

/// What one vCPU's handler keeps.
struct Kept {
    frames: [Frame; KEPT],
    count: usize,
    hook: Option<Hook>,
}
struct All([UnsafeCell<Kept>; CPUS]);
// SAFETY: each vCPU reaches only its own, and never holds a reference over an instruction that raises
// an exception.
unsafe impl Sync for All {}
static ALL: All = All([const {
    UnsafeCell::new(Kept {
        frames: [Frame {
            x: [0; 31],
            sp: 0,
            elr: 0,
            spsr: 0,
            esr: 0,
            far: 0,
            vector: 0,
            state: 0,
        }; KEPT],
        count: 0,
        hook: None,
    })
}; CPUS]);

fn kept<T>(what: impl FnOnce(&mut Kept) -> T) -> T {
    // SAFETY: this vCPU's own; the callers here raise no exception inside `what`.
    what(unsafe { &mut *ALL.0[number()].get() })
}

/// Takes this vCPU's exceptions at EL1 from now on, or gives them back to the usual handler.
pub(crate) fn hook(hook: Option<Hook>) {
    kept(|k| k.hook = hook);
}

/// Called by the vectors for each exception from EL1.
pub(crate) extern "C" fn raised(frame: &mut Frame) {
    if let Some(hook) = kept(|k| k.hook) {
        return hook(frame);
    }
    let seen = kept(|k| {
        let seen = k.count;
        if let Some(place) = k.frames.get_mut(seen) {
            *place = *frame;
        }
        k.count += 1;
        seen
    });
    if seen > 100 {
        say!(
            "too many exceptions, the last with esr {:08x} at {:x}",
            frame.esr,
            frame.elr
        );
        crate::psci::off();
    }
    step_over(frame);
}

/// Goes on behind the instruction. Where the PC itself is bad, that is where a `blr` came from.
pub(crate) fn step_over(frame: &mut Frame) {
    match frame.class() {
        SVC | HVC => (),
        FETCH | PC_ALIGNMENT | ILLEGAL => {
            frame.elr = frame.x[30];
            frame.spsr &= !IL;
        }
        _ => frame.elr += 4,
    }
}

/// Forgets the exceptions kept so far.
pub(crate) fn forget() {
    kept(|k| k.count = 0);
}

/// The first exception since [`forget`].
pub(crate) fn seen() -> Option<Frame> {
    kept(|k| (k.count > 0).then(|| k.frames[0]))
}

/// Writes what the instruction at `at` raised since [`forget`], and `x0` where it raised nothing.
pub(crate) fn tell(what: &str, at: u64, x0: u64) {
    let count = kept(|k| k.count);
    if count == 0 {
        say!("{what}: nothing, x0 {x0:#x}");
    }
    for n in 0..count.min(KEPT) {
        let frame = kept(|k| k.frames[n]);
        say!("{what}: {}", Told { frame, at });
    }
    if count > KEPT {
        say!("{what}: and {} more", count - KEPT);
    }
}

/// An exception as text. ELR_EL1 is told from the instruction's address, so that no answer depends on
/// where the compiler put it. BTYPE is left out, as a machine need not have branch targets marked.
pub(crate) struct Told {
    pub(crate) frame: Frame,
    pub(crate) at: u64,
}

impl fmt::Display for Told {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let Frame {
            elr,
            spsr,
            esr,
            far,
            vector,
            state,
            ..
        } = self.frame;
        let spsr = spsr & !BTYPE;
        write!(f, "vector {vector:03x} esr {esr:08x} spsr {spsr:08x} elr ")?;
        match elr.wrapping_sub(self.at) {
            distance @ 0..64 => write!(f, "+{distance}")?,
            _ => write!(f, "{elr:x}")?,
        }
        if self.frame.has_address() {
            write!(f, " far {far:x}")?;
        }
        write!(f, " then {state:08x}")
    }
}

/// Runs an instruction at EL1 with up to two values in `x0` and `x1`, writes which exceptions it
/// raised, and gives back `x0`.
macro_rules! tried {
    ($code:literal) => { tried!($code, 0) };
    ($code:literal, $a:expr) => { tried!($code, $a, 0) };
    ($code:literal, $a:expr, $b:expr) => { tried!($code => $code, $a, $b) };
    ($name:expr => $code:literal, $a:expr, $b:expr) => {{
        crate::cpu::forget();
        let (a, b): (u64, u64) = ($a, $b);
        let (at, x0): (u64, u64);
        // SAFETY: the instruction touches nothing that compiled code counts on, or raises an
        // exception, whose handler keeps all registers.
        unsafe {
            core::arch::asm!("adr x9, 2f", "msr nzcv, x10", "2:", $code, out("x9") at,
                in("x10") crate::cpu::FLAGS, inout("x0") a => x0, inout("x1") b => _,
                clobber_abi("C"))
        };
        crate::cpu::tell($name, at, x0);
        x0
    }};
}

/// Runs an instruction at EL1 with `x0`, and tells the first exception it raised.
macro_rules! probe {
    ($code:expr, $x0:expr) => {{
        crate::cpu::forget();
        let x0: u64 = $x0;
        // SAFETY: the instruction touches nothing that compiled code counts on, or raises an
        // exception, whose handler keeps all registers.
        unsafe { core::arch::asm!($code, inout("x0") x0 => _, clobber_abi("C")) };
        crate::cpu::seen()
    }};
}

/// Runs EL0 code until its next exception and leaves its state in the frame.
pub(crate) fn enter(frame: &mut Frame) {
    // SAFETY: EL0 code of these programs writes no memory that compiled code counts on.
    unsafe { enter_el0(frame) };
}

/// A stack for EL0 code, for each vCPU.
#[repr(C, align(16))]
struct UserStacks(UnsafeCell<[[u8; 1024]; CPUS]>);
// SAFETY: each vCPU's EL0 code uses its own.
unsafe impl Sync for UserStacks {}
static USER_STACKS: UserStacks = UserStacks(UnsafeCell::new([[0; 1024]; CPUS]));

/// A frame that starts EL0 code at `pc`.
pub(crate) fn user(pc: u64, x0: u64, x1: u64) -> Frame {
    let sp = USER_STACKS.0.get() as u64 + 1024 * (number() as u64 + 1);
    let mut frame = Frame {
        sp,
        elr: pc,
        spsr: FLAGS,
        ..Frame::default()
    };
    frame.x[0] = x0;
    frame.x[1] = x1;
    frame
}

/// Writes what ended the EL0 code at `at`.
pub(crate) fn tell_el0(what: &str, at: u64, frame: &Frame) {
    if frame.class() == SVC && frame.esr & 0xffff == DONE {
        say!("el0 {what}: nothing, x0 {:#x}", frame.x[0]);
    } else {
        say!("el0 {what}: {}", Told { frame: *frame, at });
    }
}

/// The address of EL0 code written here, which ends with a call to EL1.
macro_rules! el0_code {
    ($($code:literal),+) => {{
        let at: u64;
        // SAFETY: only takes the code's address and jumps over it.
        unsafe {
            core::arch::asm!(".arch_extension lse", ".arch_extension simd", "adr {at}, 2f", "b 3f", "2:", $($code,)+
                "svc #0xfff", "3:",
                at = out(reg) at)
        };
        at
    }};
}

/// As [`tried!`], at EL0.
macro_rules! tried_el0 {
    ($code:literal) => {
        tried_el0!($code, 0)
    };
    ($code:literal, $a:expr) => {
        tried_el0!($code, $a, 0)
    };
    ($code:literal, $a:expr, $b:expr) => {
        tried_el0!($code => $code, $a, $b)
    };
    ($name:expr => $code:literal, $a:expr, $b:expr) => {{
        let at = el0_code!($code);
        let mut frame = crate::cpu::user(at, $a, $b);
        crate::cpu::enter(&mut frame);
        crate::cpu::tell_el0($name, at, &frame);
        frame.x[0]
    }};
}

/// Reads a system register by its name in assembly.
macro_rules! read {
    ($name:literal) => {{
        let value: u64;
        // SAFETY: only reads a register.
        unsafe { core::arch::asm!(concat!("mrs {}, ", $name), out(reg) value) };
        value
    }};
}

/// Writes a system register and synchronizes.
macro_rules! set {
    ($name:literal, $value:expr) => {{
        let value: u64 = $value;
        // SAFETY: the program knows what the register does; compiled code depends on none it writes.
        unsafe { core::arch::asm!(concat!("msr ", $name, ", {}"), "isb", in(reg) value) };
    }};
}
