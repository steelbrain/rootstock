//! Every exception and interrupt.
//!
//! While ARM code runs, `rsp` is its return stack: below it lie pairs that are still wanted. So no
//! vector may push there, and each runs on a stack of the monitor's: exceptions on the main one,
//! interrupts on theirs. While either is at work, exceptions go to the crash stack, for then the
//! fault is the monitor's own.
use crate::percpu::{self, GS_CRASH_TOP, GS_IST_MAIN, KERNEL_CODE, Pointer, USER_CODE};
use crate::start::IMAGE;
use crate::vcpus::El;
use crate::way::{self, Back};
use crate::{apic, code, hearing, log, vcpus, waits, x86};
use core::arch::{asm, global_asm};
use core::cell::UnsafeCell;
use core::mem::offset_of;
use core::sync::atomic::Ordering::Relaxed;

/// What a vector's code leaves on the stack: the interrupted program's registers.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Frame {
    _pad: u64,
    /// The stack for exceptions as it was before this one.
    pub(crate) exceptions: u64,
    pub(crate) r15: u64,
    pub(crate) r14: u64,
    pub(crate) r13: u64,
    pub(crate) r12: u64,
    pub(crate) r11: u64,
    pub(crate) r10: u64,
    pub(crate) r9: u64,
    pub(crate) r8: u64,
    pub(crate) rdi: u64,
    pub(crate) rsi: u64,
    pub(crate) rbp: u64,
    pub(crate) rbx: u64,
    pub(crate) rdx: u64,
    pub(crate) rcx: u64,
    pub(crate) rax: u64,
    pub(crate) vector: u64,
    pub(crate) error: u64,
    pub(crate) rip: u64,
    pub(crate) cs: u64,
    pub(crate) flags: u64,
    pub(crate) rsp: u64,
    pub(crate) ss: u64,
}

impl Frame {
    pub(crate) fn is_ring_3(&self) -> bool {
        self.cs == u64::from(USER_CODE)
    }

    /// A general register by its number in instructions.
    pub(crate) fn general(&mut self, number: u8) -> &mut u64 {
        // A table, as a jump by one would be a guess.
        macro_rules! places {
            ($($register:ident)*) => { [$(offset_of!(Frame, $register) as u8),*] };
        }
        const PLACES: [u8; 16] =
            places!(rax rcx rdx rbx rsp rbp rsi rdi r8 r9 r10 r11 r12 r13 r14 r15);
        let place = PLACES[usize::from(number % 16)];
        let place = (&raw mut *self).wrapping_byte_add(place.into());
        // SAFETY: a field of this.
        unsafe { &mut *place.cast() }
    }
}

#[cfg(feature = "selftest")]
impl Frame {
    /// For tests that call what a vector does.
    pub(crate) const EMPTY: Frame = Frame {
        _pad: 0,
        exceptions: 0,
        r15: 0,
        r14: 0,
        r13: 0,
        r12: 0,
        r11: 0,
        r10: 0,
        r9: 0,
        r8: 0,
        rdi: 0,
        rsi: 0,
        rbp: 0,
        rbx: 0,
        rdx: 0,
        rcx: 0,
        rax: 0,
        vector: 0,
        error: 0,
        rip: 0,
        cs: 0,
        flags: 0,
        rsp: 0,
        ss: 0,
    };
}

// 256 pieces of 16 bytes. Those vectors for which the CPU pushes no error code push a 0.
global_asm!(
    ".text",
    ".balign 16",
    // Rust may refer to it from another object file.
    ".globl vectors",
    "vectors:",
    ".set n, 0",
    ".rept 256",
    ".balign 16",
    ".if n >= 32 || ((0x60227d00 >> n) & 1) == 0",
    ".byte 0x6a, 0",
    ".endif",
    ".byte 0x68",
    ".long n",
    "jmp vector_common",
    ".set n, n + 1",
    ".endr",
    ".balign 16",
    "vector_common:",
    "push rax",
    "push rcx",
    "push rdx",
    "push rbx",
    "push rbp",
    "push rsi",
    "push rdi",
    "push r8",
    "push r9",
    "push r10",
    "push r11",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    // Whoever was interrupted, ring 3 or what it has just left, `gs` may have any base. No branch decides that, which could be guessed wrong.
    "mov rax, [rip + {image} - {alias}]",
    "wrgsbase rax",
    "mov rax, gs:[{ist}]",
    "push rax",
    "push rax",
    "mov rax, gs:[{crash}]",
    "mov gs:[{ist}], rax",
    "cld",
    "clac",
    "xor ebp, ebp",
    "mov rdi, rsp",
    "call {trap}",
    "pop rcx",
    "pop rcx",
    "mov gs:[{ist}], rcx",
    "jmp {back}",
    ist = const GS_IST_MAIN,
    crash = const GS_CRASH_TOP,
    trap = sym trap,
    back = sym way::back,
    image = sym IMAGE,
    alias = const percpu::ALIAS,
);

unsafe extern "C" {
    #[link_name = "vectors"]
    static VECTORS: [[u8; 16]; 256];
}

/// The gates, two words each. Written once, before any vCPU loads them.
struct Gates(UnsafeCell<[[u64; 2]; 256]>);
// SAFETY: written by `init` alone, on the first vCPU before the others look.
unsafe impl Sync for Gates {}
static GATES: Gates = Gates(UnsafeCell::new([[0; 2]; 256]));

/// Fills the gates.
///
/// # Safety
/// Called once, at the addresses the monitor stays at, before any `load`.
pub(crate) unsafe fn init() {
    let vectors = &raw const VECTORS as u64;
    let mut gates = [[0; 2]; 256];
    for (n, gate) in gates.iter_mut().enumerate() {
        let at = vectors + n as u64 * 16;
        let stack = match n {
            1 => percpu::IST_DEBUG,
            2 => percpu::IST_NMI,
            8 => percpu::IST_DOUBLE,
            18 => percpu::IST_MACHINE,
            0..32 => percpu::IST_MAIN,
            _ => percpu::IST_INTERRUPT,
        };
        // An interrupt gate, present, for ring 0: ring 3 has no `int` of its own to give, but for the `int3` in units.
        let whose = if n as u64 == way::BREAK { 0xee } else { 0x8e };
        let low = at & 0xffff
            | u64::from(KERNEL_CODE) << 16
            | u64::from(stack) << 32
            | whose << 40
            | (at >> 16 & 0xffff) << 48;
        *gate = [low, at >> 32];
    }
    // SAFETY: the caller's: nobody reads them yet.
    unsafe { GATES.0.get().write(gates) };
}

/// Whether code there is the very first of a vector, before anything of its handler is done.
pub(crate) fn begins(at: u64) -> bool {
    let vectors = &raw const VECTORS as u64;
    at.wrapping_sub(vectors) < 256 * 16 && (at - vectors).is_multiple_of(16)
}

/// Makes this vCPU use the gates.
pub(crate) fn load() {
    let table = Pointer {
        limit: 4095,
        base: GATES.0.get() as u64,
    };
    // SAFETY: the table is static, and filled before a vCPU comes here.
    unsafe { asm!("lidt [{}]", in(reg) &raw const table, options(readonly, nostack)) };
}

/// What the vectors' code calls.
extern "C" fn trap(f: &mut Frame) -> Back {
    let back = answer(f);
    // A program can have jumped by its own return stack to an address that `iretq` refuses, and ring 0 would have the exception. An AMD CPU is
    // there already as something else comes.
    if back == Back::Any && f.is_ring_3() && !code::range(El::El0).contains(&f.rip) {
        return way::strays(f);
    }
    back
}

fn answer(f: &mut Frame) -> Back {
    #[cfg(feature = "counts")]
    if f.vector == 2 && crate::samples::taken(f) {
        return Back::Any;
    }
    let me = percpu::me();
    if f.exceptions == me.crash_top && f.vector < 32 {
        broken(f, "while handling another");
    }
    // The frame of the first is gone. If its handler went on, the ARM CPU would get the monitor's registers for its own.
    if f.vector >= 32 && !f.is_ring_3() && me.handles_interrupt(f.rsp) {
        broken(f, "in the handler of an interrupt");
    }
    match f.vector as u8 {
        vector @ (abi::VECTOR | apic::REQUEST | apic::TIMER | apic::LOOK) => {
            me.mark(vector);
            me.taken[usize::from(vector - 0xe0)].fetch_add(1, Relaxed);
            vcpus::is_alive(me.number);
            #[cfg(feature = "counts")]
            crate::exits::taken(vector);
            if vector == apic::TIMER {
                hearing::timer(me.timer.replace(0));
            }
            apic::end();
            if waits::interrupted(f) {
                Back::Any
            } else {
                way::interrupted(f)
            }
        }
        apic::SPURIOUS => Back::Any,
        _ => {
            #[cfg(feature = "selftest")]
            if let Some(hook) = me.hook.get()
                && hook(f)
            {
                return Back::Any;
            }
            if waits::refused(f) {
                return Back::Any;
            }
            way::exception(f).unwrap_or_else(|| broken(f, "in the monitor"))
        }
    }
}

fn broken(f: &Frame, when: &str) -> ! {
    log::crash(format_args!(
        "exception {} {when}: error {:#x}, address {:#x}, at image + {:#x}\n{f:#x?}",
        f.vector,
        f.error,
        x86::read_cr2(),
        f.rip.wrapping_sub(crate::start::image()),
    ))
}
