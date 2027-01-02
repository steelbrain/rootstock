//! The calls to the machine's firmware, by `hvc`.
use core::arch::asm;

const CPU_OFF: u64 = 0x8400_0002;
pub(crate) const CPU_SUSPEND: u64 = 0xc400_0001;
pub(crate) const CPU_ON: u64 = 0xc400_0003;
pub(crate) const AFFINITY_INFO: u64 = 0xc400_0004;
const SYSTEM_OFF: u64 = 0x8400_0008;

/// A call with up to three arguments, by Arm's calling convention for such calls.
pub(crate) fn call(function: u64, arguments: [u64; 3]) -> u64 {
    let [a, b, c] = arguments;
    let answer;
    // SAFETY: the convention lets the firmware change x0 to x17 and nothing else.
    unsafe {
        asm!("hvc #0", inout("x0") function => answer, inout("x1") a => _, inout("x2") b => _,
            inout("x3") c => _, clobber_abi("C"))
    };
    answer
}

/// Switches the machine off.
pub(crate) fn off() -> ! {
    call(SYSTEM_OFF, [0; 3]);
    end()
}

/// Switches on another vCPU, which finds its way by [`programs::other`](crate::programs::other).
pub(crate) fn start(cpu: u64) {
    // It starts with the MMU off.
    let entry = crate::mmu::physical(crate::start::other_start as *const ());
    let answer = call(CPU_ON, [cpu, entry, cpu]);
    if answer != 0 {
        say!("switching on vCPU {cpu}: {:x}", answer);
    }
}

/// Switches this vCPU off.
pub(crate) fn cpu_off() -> ! {
    call(CPU_OFF, [0; 3]);
    say!("a vCPU came back from CPU_OFF");
    off()
}

fn end() -> ! {
    loop {
        // SAFETY: waits, which is all there is left to do.
        unsafe { asm!("wfi") };
    }
}
