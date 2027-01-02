//! The x86 instructions Rust has no word for.
use core::arch::asm;
use core::sync::atomic::{AtomicU32, Ordering::SeqCst};

use crate::lock::Lock;
use crate::start::physical;

pub(crate) const MSR_APIC_BASE: u32 = 0x1b;
/// What an Intel CPU says of its own faults.
const MSR_ARCH_CAPABILITIES: u32 = 0x10a;
pub(crate) const MSR_TSC_DEADLINE: u32 = 0x6e0;
pub(crate) const MSR_EFER: u32 = 0xc000_0080;
pub(crate) const MSR_STAR: u32 = 0xc000_0081;
pub(crate) const MSR_LSTAR: u32 = 0xc000_0082;
pub(crate) const MSR_FMASK: u32 = 0xc000_0084;

/// `syscall` is on.
pub(crate) const EFER_SCE: u64 = 1 << 0;

pub(crate) const CR0_WP: u64 = 1 << 16;
pub(crate) const CR4_PGE: u64 = 1 << 7;
pub(crate) const CR4_FSGSBASE: u64 = 1 << 16;
pub(crate) const CR4_PCIDE: u64 = 1 << 17;
pub(crate) const CR4_OSXSAVE: u64 = 1 << 18;
pub(crate) const CR4_SMEP: u64 = 1 << 20;
pub(crate) const CR4_SMAP: u64 = 1 << 21;

/// A model-specific register's value.
///
/// # Safety
/// The register exists.
pub(crate) unsafe fn rdmsr(n: u32) -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: the caller's; it reads no memory.
    unsafe {
        asm!("rdmsr", in("ecx") n, out("eax") low, out("edx") high,
            options(nomem, nostack, preserves_flags));
    }
    u64::from(high) << 32 | u64::from(low)
}

/// Writes a model-specific register.
///
/// # Safety
/// The register exists, takes this value, and nothing the program relies on breaks by it.
pub(crate) unsafe fn wrmsr(n: u32, value: u64) {
    // SAFETY: the caller's.
    unsafe {
        asm!("wrmsr", in("ecx") n, in("eax") value as u32, in("edx") (value >> 32) as u32,
            options(nostack, preserves_flags));
    }
}

macro_rules! control_register {
    ($read:ident, $write:ident, $name:literal) => {
        pub(crate) fn $read() -> u64 {
            let value: u64;
            // SAFETY: ring 0 may read it, and reading changes nothing.
            unsafe {
                asm!(concat!("mov {}, ", $name), out(reg) value,
                    options(nomem, nostack, preserves_flags));
            }
            value
        }

        /// # Safety
        /// The value is a valid one, under which the program's memory stays as it is.
        pub(crate) unsafe fn $write(value: u64) {
            // SAFETY: the caller's.
            unsafe {
                asm!(concat!("mov ", $name, ", {}"), in(reg) value,
                    options(nostack, preserves_flags));
            }
        }
    };
}
control_register!(read_cr0, write_cr0, "cr0");
control_register!(read_cr3, write_cr3, "cr3");
control_register!(read_cr4, write_cr4, "cr4");

/// Reads 1, 2, 4 or 8 bytes with one plain `mov`, which is all that a VMM can be relied on to do for a
/// device.
///
/// # Safety
/// They can be read.
pub(crate) unsafe fn load(at: *const u8, bytes: usize) -> u64 {
    macro_rules! load {
        ($kind:ty, $mov:literal, $class:tt) => {{
            let part: $kind;
            // SAFETY: the caller's.
            unsafe { asm!($mov, out($class) part, in("rsi") at, options(nostack, preserves_flags)) };
            u64::from(part)
        }};
    }
    match bytes {
        1 => load!(u8, "mov {}, [rsi]", reg_byte),
        2 => load!(u16, "mov {:x}, [rsi]", reg),
        4 => load!(u32, "mov {:e}, [rsi]", reg),
        _ => load!(u64, "mov {}, [rsi]", reg),
    }
}

/// Writes the low 1, 2, 4 or 8 bytes in the same way.
///
/// # Safety
/// They can be written, and are no reference's.
pub(crate) unsafe fn store(at: *mut u8, bytes: usize, value: u64) {
    macro_rules! store {
        ($mov:literal, $class:tt, $value:expr) => {
            // SAFETY: the caller's.
            unsafe { asm!($mov, in($class) $value, in("rdi") at, options(nostack, preserves_flags)) }
        };
    }
    match bytes {
        1 => store!("mov [rdi], {}", reg_byte, value as u8),
        2 => store!("mov [rdi], {:x}", reg, value as u16),
        4 => store!("mov [rdi], {:e}", reg, value as u32),
        _ => store!("mov [rdi], {}", reg, value),
    }
}

/// Reads 16 bytes at once, as a CPU with AVX does by the makers' word. The monitor uses no vector register,
/// so what is in this one is the ARM program's.
///
/// # Safety
/// They can be read, `at` is a multiple of 16, and the CPU has AVX.
pub(crate) unsafe fn load_16(at: *const u8) -> u128 {
    let (mut kept, mut value) = ([0_u128; 2], 0_u128);
    // SAFETY: the caller's, and two places here. The register is as it was.
    unsafe {
        asm!("vmovups [{kept}], ymm0", "vmovdqa xmm0, [{at}]", "vmovups [{value}], xmm0", "vmovups ymm0, [{kept}]",
            kept = in(reg) &raw mut kept, value = in(reg) &raw mut value, at = in(reg) at,
            options(nostack, preserves_flags))
    };
    value
}

/// Writes 16 bytes in the same way.
///
/// # Safety
/// They can be written, `at` is a multiple of 16, they are no reference's, and the CPU has AVX.
pub(crate) unsafe fn store_16(at: *mut u8, value: u128) {
    let mut kept = [0_u128; 2];
    // SAFETY: as in `load_16`.
    unsafe {
        asm!("vmovups [{kept}], ymm0", "vmovups xmm0, [{value}]", "vmovdqa [{at}], xmm0", "vmovups ymm0, [{kept}]",
            kept = in(reg) &raw mut kept, value = in(reg) &raw const value, at = in(reg) at,
            options(nostack, preserves_flags))
    };
}

/// What `ymm0` to `ymm15` have.
pub(crate) type Vectors = [[u128; 2]; 16];

/// Runs something that may use vector registers where the ARM program's are still in the CPU. The first 16 are as they were behind it,
/// all 256 bits of them. Without AVX-512 there are no others, and nothing of the monitor's touches those.
///
/// `cargo xtask vm` goes by its name: who hashes on a short way does it behind this (`xtask/src/kept.rs`).
#[inline(never)]
pub(crate) fn keep_vectors<T>(run: impl FnOnce() -> T) -> T {
    let kept = vectors();
    let done = run();
    set_vectors(&kept);
    done
}

/// Reads them.
#[inline(always)]
pub(crate) fn vectors() -> Vectors {
    let mut now = Vectors::default();
    // SAFETY: there is room for 16 of 32 bytes each, nothing else changes, and the start has checked that the CPU has AVX.
    unsafe {
        asm!(".irp n, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15", "vmovups [{to} + \\n * 32], ymm\\n", ".endr",
            to = in(reg) &raw mut now, options(nostack, preserves_flags));
    }
    now
}

/// Writes them.
#[inline(always)]
pub(crate) fn set_vectors(to: &Vectors) {
    // SAFETY: it only reads, and Rust has nothing in these registers: the monitor's target has none for it.
    unsafe {
        asm!(".irp n, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15", "vmovups ymm\\n, [{to} + \\n * 32]", ".endr",
            to = in(reg) to, options(nostack, preserves_flags, readonly));
    }
}

/// Copies aligned words that may change meanwhile: each is whole, as it is at some moment.
///
/// # Safety
/// All of `from` can be read, all of `to` written, they are apart, and both are aligned to 4 bytes. Nobody else uses `to`.
pub(crate) unsafe fn copy_words(from: *const u32, to: *mut u32, words: usize) {
    // SAFETY: the caller's. The direction flag is always clear.
    unsafe {
        asm!("rep movsd", inout("rcx") words => _, inout("rsi") from => _, inout("rdi") to => _,
            options(nostack, preserves_flags))
    };
}

/// Forgets what the TLB has for one address.
pub(crate) fn invlpg(va: u64) {
    // SAFETY: the page tables say the same as before, and the CPU asks them again.
    unsafe { asm!("invlpg [{}]", in(reg) va, options(nostack, preserves_flags)) };
}

/// Forgets all that the TLB has, global pages too, on any CPU.
pub(crate) fn empty_tlb() {
    let now = read_cr4();
    // SAFETY: only whether entries outlive a change of tables. Any change of it empties the TLB.
    unsafe { write_cr4(now & !CR4_PGE) };
    // SAFETY: as before.
    unsafe { write_cr4(now) };
}

/// Forgets all that the TLB has, global pages and pointers to lower tables too, under every tag. By both makers'
/// manuals that is what kind 2 is.
///
/// # Safety
/// The CPU has `invpcid`.
pub(crate) unsafe fn invpcid_all() {
    let nothing = [0u64; 2];
    // SAFETY: the caller's. The page tables say the same as before, and the CPU asks them again.
    unsafe {
        asm!("invpcid {}, [{}]", in(reg) 2u64, in(reg) &raw const nothing,
            options(nostack, preserves_flags))
    };
}

/// The address of the last page fault.
pub(crate) fn read_cr2() -> u64 {
    let value: u64;
    // SAFETY: ring 0 may read it, and reading changes nothing.
    unsafe { asm!("mov {}, cr2", out(reg) value, options(nomem, nostack, preserves_flags)) };
    value
}

/// Turns on the register sets that `mask` names.
///
/// # Safety
/// CR4.OSXSAVE is set and the CPU has these sets.
pub(crate) unsafe fn write_xcr0(mask: u64) {
    // SAFETY: the caller's.
    unsafe {
        asm!("xsetbv", in("ecx") 0, in("eax") mask as u32, in("edx") (mask >> 32) as u32,
            options(nomem, nostack, preserves_flags));
    }
}

pub(crate) fn cpuid(leaf: u32, sub: u32) -> core::arch::x86_64::CpuidResult {
    core::arch::x86_64::__cpuid_count(leaf, sub)
}

/// Whether the CPU keeps programs from reading ahead what only the kernel may.
pub(crate) fn keeps_kernel_apart() -> bool {
    let (maker, more) = (cpuid(0, 0), cpuid(7, 0));
    // SAFETY: the CPU has this register if that bit is set.
    let capabilities = (more.edx & 1 << 29 != 0).then(|| unsafe { rdmsr(MSR_ARCH_CAPABILITIES) });
    crate::meltdown::is_ruled_out([maker.ebx, maker.edx, maker.ecx], capabilities)
}

/// What KVM has for its guests, by the bits of its documentation; 0 under any other hypervisor.
pub(crate) fn kvm_features() -> u32 {
    let name = [*b"KVMK", *b"VMKV", *b"M\0\0\0"].map(u32::from_le_bytes);
    // In the second place where KVM also [speaks as Hyper-V does](as_hyperv).
    let all = [0x4000_0000, 0x4000_0100];
    let is_there = |&at: &u32| {
        let leaf = cpuid(at, 0);
        [leaf.ebx, leaf.ecx, leaf.edx] == name
    };
    all.into_iter()
        .find(is_there)
        .map_or(0, |at| cpuid(at + 1, 0).eax)
}

/// Whether [`leaves_guest`] works: the VMM says so in the leaves of Hyper-V's interface, whose bit this is: a TLB is best emptied by a call.
pub(crate) fn as_hyperv() -> bool {
    let is_it = cpuid(0x4000_0001, 0).eax == u32::from_le_bytes(*b"Hv#1");
    is_it && cpuid(0x4000_0004, 0).eax & 1 << 2 != 0
}

/// This vCPU's number for [`leaves_guest`], which KVM gives out.
///
/// # Safety
/// [`as_hyperv`] says that it has one.
pub(crate) unsafe fn number_for_kvm() -> u64 {
    const VP_INDEX: u32 = 0x4000_0002;
    // SAFETY: the caller's.
    unsafe { rdmsr(VP_INDEX) }
}

/// Whether a call to KVM is Intel's instruction, and not AMD's.
pub(crate) fn calls_as_intel() -> bool {
    cpuid(0, 0).ebx == u32::from_le_bytes(*b"Genu")
}

/// Asks the host to run vCPU `cpu` in place of this one, if that has something to do but no CPU: a call that KVM's documentation has, and only
/// where [`kvm_features`] says so. `as_intel` is [`calls_as_intel`]'s, which itself is a way out of the machine.
///
/// While another vCPU is in [`leaves_guest`], KVM takes this for a call of Hyper-V's, whose number is in RCX. There is none of number 0, so
/// that nothing is done, as if the host had not listened.
pub(crate) fn yield_to(cpu: u32, as_intel: bool) {
    const YIELD: u64 = 11;
    // SAFETY: it reads and writes no memory.
    unsafe { call_kvm(YIELD, u64::from(cpu), as_intel) };
}

/// A call of KVM's own with one word and a 0. What it answers.
///
/// # Safety
/// There is KVM, and what the call writes is the caller's.
unsafe fn call_kvm(number: u64, word: u64, as_intel: bool) -> u64 {
    let mut answer = number;
    // SAFETY: the call changes RAX alone, and the memory that the caller knows of. RBX is the compiler's, so it is put back.
    unsafe {
        asm!("xchg rbx, rdx", "test r9d, r9d", "jz 2f", "vmcall", "jmp 3f", "2:", "vmmcall", "3:", "xchg rbx, rdx",
            inout("rdx") word => _, in("rcx") 0_u64, in("r9") u32::from(as_intel), inout("rax") answer, options(nostack));
    }
    answer
}

/// The time of day in ns since 1970, and what the time-stamp counter was then: a call that KVM's documentation has. `None`: the host doesn't say
/// it, as one whose own clock is something else than that counter.
pub(crate) fn time_of_day() -> Option<(u64, u64)> {
    const PAIR: u64 = 9;
    /// Seconds, nanoseconds, the counter, and what is of no use here.
    #[repr(C, align(64))]
    struct Pair([u64; 8]);
    static ANSWER: Lock<Pair> = Lock::new(Pair([0; 8]));
    if kvm_features() == 0 {
        return None;
    }
    let mut answer = ANSWER.lock();
    // As in `yield_to`, another one's call may be in the way of this.
    for _ in 0..4 {
        let at = physical(&raw mut *answer);
        // SAFETY: there is KVM, and it writes 64 bytes there, which are this vCPU's as long as it has the lock.
        if unsafe { call_kvm(PAIR, at, calls_as_intel()) } == 0 {
            let [seconds, ns, counter, ..] = answer.0;
            return Some((seconds * 1_000_000_000 + ns, counter));
        }
    }
    None
}

/// What a call to empty TLBs says, as Hyper-V's specification lays it out: which address space, how, and a bit for each vCPU.
#[repr(C, align(32))]
pub(crate) struct Empties(pub(crate) [u64; 3]);

/// Has KVM empty a TLB as `order`, at physical `at`, says. Whether it did: then each vCPU that is named there was out of the guest at some
/// moment since this was called. KVM throws out those that are in it and waits for that, and does not wait for one that is out already, whatever that
/// one waits for. `as_intel` as for [`yield_to`].
///
/// Once a guest has said what it is, KVM takes every call of all vCPUs as Hyper-V's, so this says it for the moment of the call only. Another
/// that ends meanwhile may take it back too early, and then KVM doesn't know this one: the caller asks again.
///
/// # Safety
/// [`as_hyperv`] says that it works, and at `at` is an [`Empties`].
pub(crate) unsafe fn leaves_guest(at: u64, as_intel: bool) -> bool {
    const GUEST_IS: u32 = 0x4000_0000;
    /// Those that are in here.
    static CALLERS: AtomicU32 = AtomicU32::new(0);
    const EMPTY_SPACE: u64 = 2;
    // No call of KVM's own, for which it is taken when it comes too late.
    let mut result = u64::MAX;
    CALLERS.fetch_add(1, SeqCst);
    // SAFETY: the register is there, and any number but 0 will do.
    unsafe { wrmsr(GUEST_IS, 1) };
    #[cfg(feature = "selftest")]
    {
        // In tests every 16th call comes too late, as if another caller had ended right before it.
        static CALLS: AtomicU32 = AtomicU32::new(0);
        if CALLS.fetch_add(1, SeqCst) % 16 == 15 {
            // SAFETY: as at the end.
            unsafe { wrmsr(GUEST_IS, 0) };
        }
    }
    // SAFETY: the call reads what the caller has put at `at`, and changes RAX alone.
    unsafe {
        asm!("test r9d, r9d", "jz 2f", "vmcall", "jmp 3f", "2:", "vmmcall", "3:",
            in("r9") u32::from(as_intel), in("rcx") EMPTY_SPACE, in("rdx") at, in("r8") 0, inout("rax") result, options(nostack));
    }
    if CALLERS.fetch_sub(1, SeqCst) == 1 {
        // SAFETY: as above, and with 0 all calls are KVM's own again.
        unsafe { wrmsr(GUEST_IS, 0) };
    }
    result == 0
}

pub(crate) fn rdtsc() -> u64 {
    // SAFETY: every x86-64 CPU has it, and it reads no memory.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Hands `call` to the VMM and comes back when it lets this vCPU go on.
pub(crate) fn call_vmm(call: abi::Call) {
    call_vmm_with(call as u32);
}

/// The same with what else belongs to the call.
pub(crate) fn call_vmm_with(value: u32) {
    // SAFETY: the port is the VMM's alone. It may read the shared page meanwhile, so memory counts
    // as used.
    unsafe {
        asm!("out dx, eax", in("dx") abi::PORT, in("eax") value,
            options(nostack, preserves_flags));
    }
}

/// Sleeps until an interrupt has been handled. Interrupts are off before and after; one that came
/// before the call ends the sleep at once, as `sti` takes effect only after `hlt` has begun.
pub(crate) fn sleep() {
    // Were they on, the one that is to end the sleep might be taken right before it, and nothing would end it.
    #[cfg(feature = "selftest")]
    assert!(!lets_interrupts_in(), "a sleep that nothing may end");
    // SAFETY: the interrupts' vectors have stacks of their own and keep every register.
    unsafe { asm!("sti", "hlt", "cli") };
}

/// Takes the interrupts that are waiting, and goes on. Interrupts are off before and after.
pub(crate) fn interrupts_for_a_moment() {
    // SAFETY: as in `sleep`. The first instruction behind `sti` still runs before any of them.
    unsafe { asm!("sti", "nop", "nop", "cli") };
}

fn flags() -> u64 {
    let flags: u64;
    // SAFETY: it reads the flags, by way of a word below the stack's end, where nobody has anything.
    unsafe { asm!("pushfq", "pop {}", out(reg) flags, options(preserves_flags)) };
    flags
}

/// Whether interrupts are on.
pub(crate) fn lets_interrupts_in() -> bool {
    flags() & 1 << 9 != 0
}

/// Whether DF is set, with which a copy goes down and not up.
#[cfg(feature = "checks")]
pub(crate) fn goes_backwards() -> bool {
    flags() & 1 << 10 != 0
}

/// `rsp`.
pub(crate) fn stack() -> u64 {
    let here: u64;
    // SAFETY: reads a register.
    unsafe { asm!("mov {}, rsp", out(reg) here, options(nomem, nostack, preserves_flags)) };
    here
}

/// Runs this with interrupts off. Behind it they are as they were.
pub(crate) fn without_interrupts(run: impl FnOnce()) {
    let were_on = lets_interrupts_in();
    interrupts_off();
    run();
    if were_on {
        interrupts_on();
    }
}

/// Lets interrupts in from the instruction behind the next one on.
pub(crate) fn interrupts_on() {
    // SAFETY: as in `sleep`.
    unsafe { asm!("sti") };
}

/// Keeps them out again.
pub(crate) fn interrupts_off() {
    // SAFETY: with interrupts off everything runs as before.
    unsafe { asm!("cli") };
}

/// This vCPU does nothing any more.
pub(crate) fn halt() -> ! {
    loop {
        // SAFETY: with interrupts off, no code runs after it.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}
