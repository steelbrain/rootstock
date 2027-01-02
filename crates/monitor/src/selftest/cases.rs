//! What an ordinary x86-64 kernel pays, as a guest of the same host, for what the measuring programs `timer`, `wake`,
//! `events`, `hash` and `relay` of `bare` do on ARM: `cargo xtask case` shows both. The parts have the same names, and are written alike.
//!
//! It is a kernel of its own as far as that matters: its gates, its handlers, which do no more than they must, and an end
//! of the interrupt in memory, as systems do it on KVM.
use core::arch::{asm, global_asm};
use core::fmt::{self, Write as _};
use core::hint::{black_box, spin_loop};
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use bare::relay;

use super::{end, meet};
use crate::paging::{ADDRESS, DATA, GLOBAL, TEXT, USER_DATA, USER_TEXT, entry, map};
use crate::percpu::{KERNEL_CODE, PerCpu, Pointer, me, number, taken, window};
use crate::x86::{self, invlpg, rdtsc, sleep};
use crate::{apic, heap, layout::PAGE, log, start};

const SAMPLES: usize = 256;
/// More than the second cache of any CPU that this is for.
const CACHES: u64 = 4 << 20;
/// The flags of the serial port that `run-vm` has.
const FLAGS: u64 = 0x0900_0018;

fn say(name: &str, all: &mut [u64], times: u64) {
    all.sort_unstable();
    let count = all.len();
    let [least, middle, most] = [0, count / 2, count - 1].map(|n| {
        let ps = u128::from(all[n]) * 1_000_000_000_000 / u128::from(start::boot().tsc_hz * times);
        (ps / 1000, ps % 1000 / 100)
    });
    log::log!(
        "{name}: {}.{} ns, {}.{} to {}.{}, of {count}",
        middle.0,
        middle.1,
        least.0,
        least.1,
        most.0,
        most.1
    );
}

/// The time-stamp counter, read neither before nor after its turn.
fn now() -> u64 {
    // SAFETY: only waits.
    unsafe { asm!("lfence", options(nostack, preserves_flags)) };
    rdtsc()
}

/// As often as there is room for: what `once` says it took.
fn sample(name: &str, times: u64, mut once: impl FnMut() -> u64) {
    once();
    let mut all = [0; SAMPLES];
    all.fill_with(once);
    say(name, &mut all, times);
}

fn measure(name: &str, times: u64, mut each: impl FnMut()) {
    sample(name, times, || {
        let since = now();
        each();
        now() - since
    });
}

global_asm!(
    // The state, as the CPU wants it, at rdi, and rsi to rdx blocks of 64 bytes.
    ".globl case_hash",
    "case_hash:",
    "vzeroupper",
    // Four rounds, and unless it is one of the last four times, the words for the rounds 16 further on.
    ".macro hash_rounds a, b, c, d, more",
    "movdqa xmm0, [rcx]",
    "add rcx, 16",
    "paddd xmm0, xmm\\a",
    "sha256rnds2 xmm2, xmm1, xmm0",
    "pshufd xmm0, xmm0, 0x0e",
    "sha256rnds2 xmm1, xmm2, xmm0",
    ".if \\more",
    "movdqa xmm7, xmm\\d",
    "palignr xmm7, xmm\\c, 4",
    "sha256msg1 xmm\\a, xmm\\b",
    "paddd xmm\\a, xmm7",
    "sha256msg2 xmm\\a, xmm\\d",
    ".endif",
    ".endm",
    "movdqa xmm1, [rdi]",
    "movdqa xmm2, [rdi + 16]",
    "2:",
    "lea rcx, [rip + case_hash_constants]",
    "movdqa xmm8, xmm1",
    "movdqa xmm9, xmm2",
    ".irp n, 3, 4, 5, 6",
    "movdqu xmm\\n, [rsi + 16 * (\\n - 3)]",
    "pshufb xmm\\n, [rip + case_hash_swap]",
    ".endr",
    ".rept 3",
    "hash_rounds 3, 4, 5, 6, 1",
    "hash_rounds 4, 5, 6, 3, 1",
    "hash_rounds 5, 6, 3, 4, 1",
    "hash_rounds 6, 3, 4, 5, 1",
    ".endr",
    "hash_rounds 3, 4, 5, 6, 0",
    "hash_rounds 4, 5, 6, 3, 0",
    "hash_rounds 5, 6, 3, 4, 0",
    "hash_rounds 6, 3, 4, 5, 0",
    "paddd xmm1, xmm8",
    "paddd xmm2, xmm9",
    "add rsi, 64",
    "dec rdx",
    "jnz 2b",
    "movdqa [rdi], xmm1",
    "movdqa [rdi + 16], xmm2",
    "ret",
    ".balign 16",
    "case_hash_swap:",
    ".long 0x00010203, 0x04050607, 0x08090a0b, 0x0c0d0e0f",
    "case_hash_constants:",
    ".long 0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5",
    ".long 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174",
    ".long 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da",
    ".long 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967",
    ".long 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85",
    ".long 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070",
    ".long 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3",
    ".long 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2",
);

unsafe extern "C" {
    static case_hash: [u8; 0];
}

/// Memory of that size.
fn caches() -> *const u8 {
    match heap::zeroed(CACHES.ilog2() as usize - 12) {
        Some(memory) => heap::reach(memory),
        None => log::crash(format_args!("no memory")),
    }
}

/// Reads that many bytes of [`caches`].
fn read(memory: *const u8, bytes: u64) {
    for at in (0..bytes).step_by(64) {
        let at = memory.wrapping_add(at as usize);
        // SAFETY: memory of ours, of that length.
        black_box(unsafe { at.read_volatile() });
    }
}

fn us(n: u64) -> u64 {
    n * start::boot().tsc_hz / 1_000_000
}

pub(super) fn timer(number: u32) -> ! {
    let far = us(4_000_000);
    measure("a deadline put off", 100, || {
        for _ in 0..100 {
            apic::deadline(rdtsc() + far);
        }
    });
    let mut left = far / 2;
    measure("an earlier deadline", 100, || {
        for _ in 0..100 {
            left -= us(16);
            apic::deadline(rdtsc() + left);
        }
    });
    take_over();
    measure(
        "a deadline that comes, taken, ended and put off",
        20,
        || {
            for _ in 0..20 {
                let before = taken(apic::TIMER);
                apic::deadline(rdtsc() + 1);
                while taken(apic::TIMER) == before {
                    x86::interrupts_for_a_moment();
                }
                apic::deadline(rdtsc() + far);
            }
        },
    );
    apic::deadline(0);
    end(number)
}

pub(super) fn wake(number: u32) -> ! {
    static ASLEEP: AtomicU64 = AtomicU64::new(0);
    static WOKE: AtomicU64 = AtomicU64::new(0);
    take_over();
    if number == 0 {
        let memory = caches();
        for (name, reads) in [("at once, warm", 0), ("at once, cold", CACHES)] {
            sample(name, 1, || {
                read(memory, reads);
                apic::send(0, apic::REQUEST);
                let since = now();
                sleep();
                now() - since
            });
        }
    }
    meet();
    let mut round = 0;
    for (name, gap, alone) in [
        ("after 20 us", 20, false),
        ("after 200 us", 200, false),
        ("after 1 ms", 1_000, false),
        ("after 5 ms", 5_000, false),
        ("the send alone, after 1 ms", 1_000, true),
    ] {
        if number == 0 {
            sample(name, 1, || {
                round += 1;
                while ASLEEP.load(SeqCst) != round {
                    spin_loop();
                }
                let since = now();
                while now() - since < us(gap) {
                    spin_loop();
                }
                WOKE.store(0, SeqCst);
                let sent = now();
                apic::send(1, apic::REQUEST);
                let went = now();
                while WOKE.load(SeqCst) == 0 {
                    spin_loop();
                }
                if alone {
                    went - sent
                } else {
                    WOKE.load(SeqCst) - sent
                }
            });
        } else {
            // As many as `sample` has, and the first.
            for _ in 0..=SAMPLES {
                round += 1;
                let before = taken(apic::REQUEST);
                ASLEEP.store(round, SeqCst);
                while taken(apic::REQUEST) == before {
                    sleep();
                }
                WOKE.store(now(), SeqCst);
            }
        }
    }
    end(number)
}

/// Where the case has its pages: far from all that is the monitor's.
fn place(page: u64) -> u64 {
    (start::image() >> 39 << 39) + (super::GIBS[1] << 30) + page * PAGE
}
/// Ring 3's code, a page of data, and one that isn't there.
const CODE: u64 = 0;
const LOADED: u64 = 1;
const NOTHING: u64 = 2;

/// How many vCPUs run code that reads the page, and how many have dropped it at the last change.
static READERS: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// The calls and faults of the first vCPU, which its handlers count.
static TRAPS: AtomicU64 = AtomicU64::new(0);

// The handlers. The exceptions' stack holds the error code, and where to go on.
global_asm!(
    ".globl case_fault", "case_fault:",
    "inc qword ptr [rip + {traps}]",
    "add rsp, 8",
    // Behind the load, which has 3 bytes.
    "add qword ptr [rsp], 3",
    "iretq",
    ".globl case_call", "case_call:",
    "inc qword ptr [rip + {traps}]",
    // Ring 3's last call goes back to who entered it.
    "test esi, esi",
    "jz 2f",
    "sysretq",
    "2: jmp r12",
    ".irp vector, 0xe1, 0xe2, 0xe3",
    ".balign 16",
    ".globl case_interrupt_\\vector", "case_interrupt_\\vector:",
    "push rdi",
    "mov edi, \\vector",
    "jmp 3f",
    ".endr",
    "3:",
    ".irp register, rax, rcx, rdx, rsi, r8, r9, r10, r11",
    "push \\register",
    ".endr",
    "cld",
    // 5 words from the CPU and 9 from here: the stack is aligned.
    "call {interrupt}",
    ".irp register, r11, r10, r9, r8, rsi, rdx, rcx, rax, rdi",
    "pop \\register",
    ".endr",
    "iretq",
    // Ring 3's code: esi times, with the address rdi.
    ".globl case_calls", "case_calls:",
    "2: dec esi",
    "syscall",
    "jmp 2b",
    ".globl case_loads", "case_loads:",
    "2: mov rax, [rdi]",
    "dec esi",
    "jnz 2b",
    "syscall",
    ".globl case_end", "case_end:",
    traps = sym TRAPS,
    interrupt = sym interrupt,
);

unsafe extern "C" {
    static case_fault: [u8; 0];
    static case_call: [u8; 0];
    #[link_name = "case_interrupt_0xe1"]
    static case_request: [u8; 0];
    #[link_name = "case_interrupt_0xe2"]
    static case_timer: [u8; 0];
    #[link_name = "case_interrupt_0xe3"]
    static case_look: [u8; 0];
    static case_calls: [u8; 0];
    static case_loads: [u8; 0];
    static case_end: [u8; 0];
}

extern "C" fn interrupt(vector: u32) {
    let taken = &me().taken[vector as usize - 0xe0];
    taken.fetch_add(1, SeqCst);
    if vector == u32::from(apic::LOOK) {
        invlpg(place(LOADED));
        DROPPED.fetch_add(1, SeqCst);
    }
    apic::end();
}

/// Has the case's handlers take what this vCPU gets from now on. All else still crashes as before.
fn take_over() {
    static GATES: [[AtomicU64; 2]; 256] = [const { [const { AtomicU64::new(0) }; 2] }; 256];
    if number() == 0 {
        let mut old = Pointer { limit: 0, base: 0 };
        // SAFETY: it only writes there.
        unsafe { asm!("sidt [{}]", in(reg) &raw mut old, options(nostack, preserves_flags)) };
        let old = old.base as *const [u64; 2];
        for (n, gate) in GATES.iter().enumerate() {
            // SAFETY: the monitor's gates are as many, and nobody writes them any more.
            let mut words = unsafe { old.wrapping_add(n).read() };
            let handler = match n {
                14 => &raw const case_fault,
                0xe1 => &raw const case_request,
                0xe2 => &raw const case_timer,
                0xe3 => &raw const case_look,
                _ => ptr::null(),
            } as u64;
            if handler != 0 {
                // Its stack stays.
                let rest = words[0] & 0x0000_ffff_0000_0000 | u64::from(KERNEL_CODE) << 16;
                words = [
                    rest | handler & 0xffff | (handler >> 16 & 0xffff) << 48,
                    handler >> 32,
                ];
            }
            for (to, word) in gate.iter().zip(words) {
                to.store(word, SeqCst);
            }
        }
    }
    meet();
    let new = Pointer {
        limit: 4095,
        base: GATES.as_ptr() as u64,
    };
    // SAFETY: the gates are static, and the first vCPU has filled them.
    unsafe {
        asm!("lidt [{}]", in(reg) &raw const new, options(readonly, nostack, preserves_flags))
    };
}

/// Runs ring 3's code, `times` times.
fn program(code: *const [u8; 0], times: u32, address: u64) {
    let at = place(CODE) + (code as u64 - &raw const case_calls as u64);
    // SAFETY: the code changes these registers alone, and the handler of its last call comes back here, in ring 0 and with
    // the stack as it is. Interrupts stay off.
    unsafe {
        asm!("lea r12, [rip + 2f]", "sysretq", "2:", inout("rcx") at => _, inout("r11") 2u64 => _, out("r12") _,
            inout("esi") times => _, inout("rdi") address => _, out("rax") _)
    };
}

/// A part whose `each` takes so many calls and faults.
fn traps(name: &str, times: u64, mut each: impl FnMut()) {
    measure(name, times, || {
        let before = TRAPS.load(SeqCst);
        each();
        if TRAPS.load(SeqCst) - before != times {
            log::crash(format_args!("{name}: not {times} traps"));
        }
    });
}

fn load(at: u64) {
    // SAFETY: the page is there, or else the handler goes on behind the load. It has 3 bytes.
    unsafe { asm!("mov rax, [rdi]", in("rdi") at, out("rax") _, options(nostack, readonly)) };
}

/// The entry of a page of the case.
fn leaf(page: u64) -> *mut u64 {
    let mut table = x86::read_cr3() & ADDRESS;
    for level in (2..=4).rev() {
        // SAFETY: the monitor's own tables, which `map` has made for this address.
        table = unsafe { entry(table, place(page), level).read() } & ADDRESS;
    }
    entry(table, place(page), 1)
}

/// 20 interrupts, each taken by the vCPU before the next.
fn interrupts(other: &PerCpu) {
    (0..20).for_each(|_| one(other));
}

fn one(other: &PerCpu) {
    let taken = &other.taken[usize::from(apic::REQUEST) - 0xe0];
    let before = taken.load(SeqCst);
    apic::send(other.number, apic::REQUEST);
    while taken.load(SeqCst) == before {
        spin_loop();
    }
}

pub(super) fn events(number: u32) -> ! {
    static AREAS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    static TOLD: AtomicU64 = AtomicU64::new(0);
    static OVER: AtomicU64 = AtomicU64::new(0);
    AREAS[number as usize].store(ptr::from_ref(me()) as u64, SeqCst);
    take_over();
    if number > 0 {
        while TOLD.load(SeqCst) < u64::from(number) {
            spin_loop();
        }
        // SAFETY: the handlers keep every register, and have stacks of their own.
        unsafe { asm!("sti") };
        READERS.fetch_add(1, SeqCst);
        while OVER.load(SeqCst) == 0 {
            load(place(LOADED));
        }
        // SAFETY: as it was.
        unsafe { asm!("cli") };
        end(number)
    }

    let root = x86::read_cr3();
    let frames = [heap::zeroed(0), heap::zeroed(0), heap::zeroed(0)];
    let [Some(code), Some(data), Some(second)] = frames else {
        log::crash(format_args!("no memory"))
    };
    let len = &raw const case_end as usize - &raw const case_calls as usize;
    // SAFETY: a frame of ours, longer than this code.
    unsafe {
        ptr::copy_nonoverlapping((&raw const case_calls).cast::<u8>(), heap::reach(code), len)
    };
    for (page, frame, bits) in [
        (LOADED, data, DATA & !GLOBAL),
        (CODE, code, USER_TEXT & !GLOBAL),
    ] {
        // SAFETY: nothing else is there, and the other vCPUs wait.
        let done = unsafe { map(root & ADDRESS, place(page), frame, PAGE, bits) };
        if let Err(error) = done {
            log::crash(format_args!("no page for the case: {error:?}"));
        }
    }
    // SAFETY: a table of ours, and a frame of ours.
    unsafe {
        ptr::copy_nonoverlapping(
            heap::reach(root & ADDRESS),
            heap::reach(second),
            PAGE as usize,
        )
    };

    // SAFETY: the register takes any address in this half, and is put back below.
    let call = unsafe { x86::rdmsr(x86::MSR_LSTAR) };
    // SAFETY: as above.
    unsafe { x86::wrmsr(x86::MSR_LSTAR, &raw const case_call as u64) };
    // One more goes back out of ring 3.
    traps("a call and back", 1_001, || {
        program(&raw const case_calls, 1_001, 0);
    });
    traps("a program's fault and back", 101, || {
        program(&raw const case_loads, 100, place(NOTHING));
    });
    traps("the kernel's fault and back", 100, || {
        (0..100).for_each(|_| load(place(NOTHING)));
    });
    let memory = caches();
    let cold = |name, once: &dyn Fn()| {
        sample(name, 1, || {
            read(memory, CACHES);
            let since = now();
            once();
            now() - since
        });
    };
    cold("nothing, cold", &|| {});
    cold("a program's load and call, cold", &|| {
        program(&raw const case_loads, 1, place(LOADED));
    });
    cold("a program's fault and call, cold", &|| {
        program(&raw const case_loads, 1, place(NOTHING));
    });
    cold("the kernel's fault and back, cold", &|| {
        load(place(NOTHING));
    });
    // SAFETY: what it was.
    unsafe { x86::wrmsr(x86::MSR_LSTAR, call) };

    // SAFETY: the handlers keep every register, and have stacks of their own.
    unsafe { asm!("sti") };
    measure("an interrupt to itself, taken and ended", 20, || {
        interrupts(me());
    });
    let memory = caches();
    let cold = |name, once: &dyn Fn()| {
        sample(name, 1, || {
            read(memory, CACHES);
            let since = now();
            once();
            now() - since
        });
    };
    cold("nothing, cold", &|| {});
    cold("an interrupt to itself, cold", &|| one(me()));
    let flags = window(start::boot().guest_physical(FLAGS)).cast::<u32>();
    measure("a read of a device", 10, || {
        for _ in 0..10 {
            // SAFETY: a register of the VMM's serial port, whose read changes nothing.
            unsafe { flags.read_volatile() };
        }
    });

    // Each has a number, by which the CPU keeps its translations.
    const KEEP: u64 = 1 << 63;
    let tagged = x86::read_cr4() & x86::CR4_PCIDE != 0;
    let of = |table: u64, tag: u64| table | if tagged { KEEP | tag } else { 0 };
    let roots = [of(root & ADDRESS, 0x701), of(second, 0x702)];
    measure("other tables, and a load by them", 100, || {
        for n in 0..100 {
            // SAFETY: both map the same.
            unsafe { x86::write_cr3(roots[n % 2]) };
            load(place(LOADED));
        }
    });
    // SAFETY: what it was.
    unsafe { x86::write_cr3(root) };

    let place_of = leaf(LOADED);
    let changes = |name| {
        let others = READERS.load(SeqCst);
        measure(name, 50, || {
            for n in 0..50 {
                // The software's bits, which change nothing.
                // SAFETY: the entry of a page that is there all the time.
                unsafe { place_of.write_volatile(data | DATA & !GLOBAL | (n & 1) << 9) };
                DROPPED.store(0, SeqCst);
                if others != 0 {
                    apic::send_set((2 << others) - 2, apic::LOOK);
                }
                invlpg(place(LOADED));
                while DROPPED.load(SeqCst) != others {
                    spin_loop();
                }
                load(place(LOADED));
            }
        });
    };
    let with = |readers| {
        TOLD.store(readers, SeqCst);
        while READERS.load(SeqCst) < readers {
            spin_loop();
        }
    };
    changes("a page's TLBI and a load there, nobody else at it");
    with(1);
    changes("the same, 1 other at it");
    // SAFETY: that vCPU has put its area there, which stays.
    let other = unsafe { &*(AREAS[1].load(SeqCst) as *const PerCpu) };
    measure("an interrupt to another vCPU, until taken", 20, || {
        interrupts(other);
    });
    with(3);
    changes("the same, 3 others at it");
    OVER.store(1, SeqCst);
    // SAFETY: as it was.
    unsafe { asm!("cli") };
    end(number)
}

/// ABEF, CDGH: what a hash begins with.
const FIRST: [u32; 8] = [
    0x9b05_688c,
    0x510e_527f,
    0xbb67_ae85,
    0x6a09_e667,
    0x5be0_cd19,
    0x1f83_d9ab,
    0xa54f_f53a,
    0x3c6e_f372,
];
/// H0 of it behind a block of zeros.
const OF_ZEROS: u32 = 0xda56_98be;

pub(super) fn hash(number: u32) -> ! {
    #[repr(align(16))]
    struct State([u32; 8]);
    if !core::arch::x86_64::__cpuid_count(7, 0).ebx & 1 << 29 != 0 {
        log::crash(format_args!("this CPU has no instructions for SHA-256"));
    }
    let memory = caches();
    let mut state = State(FIRST);
    let mut hash = |blocks: u64| {
        // SAFETY: reads that much of the memory, writes the state, and changes these registers alone.
        unsafe {
            asm!("call {case_hash}", case_hash = sym case_hash, in("rdi") state.0.as_mut_ptr(),
                inout("rsi") memory => _, inout("rdx") blocks => _, out("rcx") _, out("xmm0") _, out("xmm1") _,
                out("xmm2") _, out("xmm3") _, out("xmm4") _, out("xmm5") _, out("xmm6") _, out("xmm7") _,
                out("xmm8") _, out("xmm9") _)
        };
        state.0[3]
    };
    let of_zeros = hash(1);
    assert!(of_zeros == OF_ZEROS, "a wrong hash: {of_zeros:x}");
    measure("SHA-256 of 16 KiB", 4, || {
        for _ in 0..4 {
            hash((1 << 14) / 64);
        }
    });
    end(number)
}

/// Of `run-vm`'s serial port, which whoever counts hears.
const SERIAL: u64 = 0x0900_0000;

/// A part whose lines are told where the ARM programs tell theirs, for what the CPU counts between them.
struct Part {
    name: &'static str,
    all: [u64; SAMPLES],
    count: usize,
    times: u64,
    since: (u64, u64),
}

impl Part {
    fn begin(name: &'static str, times: u64) -> Part {
        let part = Part {
            name,
            all: [0; SAMPLES],
            count: 0,
            times,
            since: (0, 0),
        };
        part.tell(format_args!("begin {name}"));
        part
    }

    #[expect(
        clippy::unused_self,
        reason = "only a part has something to tell there"
    )]
    fn tell(&self, line: fmt::Arguments<'_>) {
        struct Port(*mut u32);
        impl fmt::Write for Port {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                for byte in s.bytes() {
                    // SAFETY: the register that takes what is sent.
                    unsafe { self.0.write_volatile(byte.into()) };
                }
                Ok(())
            }
        }
        let mut port = Port(window(start::boot().guest_physical(SERIAL)).cast());
        // It takes everything.
        _ = writeln!(port, "{line}");
    }

    fn add(&mut self, took: u64) {
        if let Some(place) = self.all.get_mut(self.count) {
            *place = took;
            self.count += 1;
        }
        self.since = (self.since.0 + self.times, self.since.1 + took);
        if self.since.1 >= start::boot().tsc_hz / 200 {
            self.tell(format_args!("turn {}", self.since.0));
            self.since = (0, 0);
        }
    }

    fn end(mut self) {
        self.tell(format_args!("end {}", self.since.0));
        say(self.name, &mut self.all[..self.count], self.times);
    }
}

// The end of a program of the relay: back to who entered it.
global_asm!(".globl case_over", "case_over:", "mov rsp, r13", "jmp r12");
unsafe extern "C" {
    static case_over: [u8; 0];
}

/// The programs' stack, a page behind their numbers.
const STACK: u64 = relay::DATA + relay::DATA_PAGES * RELAY_PAGE;
/// ARM's.
const RELAY_PAGE: u64 = 1 << 14;

fn frames(len: u64) -> u64 {
    match heap::zeroed(len.div_ceil(PAGE).next_power_of_two().ilog2() as usize) {
        Some(at) => at,
        None => log::crash(format_args!("no memory")),
    }
}

/// Maps so many bytes by small pages, as systems do with what is in files.
fn pages(root: u64, va: u64, frame: u64, len: u64, flags: u64) {
    for at in (0..len).step_by(PAGE as usize) {
        // SAFETY: tables of the case's own, in which nothing is there yet.
        let done = unsafe { map(root, va + at, frame + at, PAGE, flags) };
        if let Err(error) = done {
            log::crash(format_args!("no page for the relay: {error:?}"));
        }
    }
}

/// Writes code that is for `at` and on to the frames from `frame` on.
fn put(at: u64, frame: u64) -> impl FnMut(u64, &[u8]) {
    move |to, bytes| {
        let place = heap::reach(frame + (to - at));
        // SAFETY: frames of the case's own, and as much as is mapped of them.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), place, bytes.len()) };
    }
}

/// Tables of the kernel's half and a program's own low one.
fn relay_program(n: usize, kernel: u64, library: u64) -> u64 {
    let root = frames(PAGE);
    // SAFETY: a table of ours, and a frame of ours.
    unsafe {
        ptr::copy_nonoverlapping(heap::reach(kernel), heap::reach(root), PAGE as usize);
    };
    // SAFETY: the low half's first entry of that frame.
    unsafe { heap::reach(root).cast::<u64>().write(0) };
    let (code, data) = (
        frames(relay::OWN_PAGES * RELAY_PAGE),
        frames(relay::DATA_PAGES * RELAY_PAGE),
    );
    relay::program(relay::Cpu::X86, n, &mut put(relay::OWN, code));
    let (text, numbers) = (USER_TEXT & !GLOBAL, USER_DATA & !GLOBAL);
    for (va, frame, count, flags) in [
        (relay::OWN, code, relay::OWN_PAGES, text),
        (relay::LIBRARY, library, relay::LIBRARY_PAGES, text),
        (relay::DATA, data, relay::DATA_PAGES, numbers),
    ] {
        pages(root, va, frame, count * RELAY_PAGE, flags);
    }
    pages(root, STACK, frames(PAGE), PAGE, numbers);
    root
}

/// One turn of a program: the kernel's work before it, then its own.
fn turn(n: usize, root: u64, calls: usize, has_tags: bool) {
    let way = relay::kernel_way(place(RELAY_AT), n % relay::WAYS as usize);
    // SAFETY: the kernel's code there is a function that changes no register but those that any may.
    unsafe {
        asm!("call {}", in(reg) way, out("rax") _, out("rcx") _, out("rdx") _, out("rsi") _, out("r10") _);
    };
    // Six numbers for programs' translations, as Linux has them, so what is known of the last fifty goes.
    let tag = if has_tags { 0x701 + n as u64 % 6 } else { 0 };
    // SAFETY: the kernel's half is the same.
    unsafe { x86::write_cr3(root | tag) };
    // SAFETY: the code changes these registers alone, and has a stack of its own. The handler of its last call comes back here, in ring 0
    // and with this stack. Interrupts stay off.
    unsafe {
        asm!("mov r13, rsp", "lea r12, [rip + 2f]", "mov rsp, r8", "sysretq", "2:",
            in("r8") STACK + PAGE, inout("rcx") relay::DRIVER => _, inout("r11") 2u64 => _,
            inout("rdi") calls as u64 => _, out("rax") _, out("rdx") _, out("rsi") _, out("r10") _,
            out("r12") _, out("r13") _)
    };
}

/// The kernel's part of the relay, in pages of [`place`].
const RELAY_AT: u64 = 1024;

pub(super) fn relay(number: u32) -> ! {
    use relay::{Cpu, KERNEL_PAGES, LIBRARY, LIBRARY_PAGES, MANY, PROGRAMS, RUNS};
    const NAMES: [[&str; 2]; RUNS.len()] = [
        ["a turn of 320 calls", "320 calls, the same program again"],
        ["a turn of 1280 calls", "1280 calls, the same program again"],
        ["a turn of 2560 calls", "2560 calls, the same program again"],
        ["a turn of 7680 calls", "7680 calls, the same program again"],
        [
            "a turn of 25600 calls",
            "25600 calls, the same program again",
        ],
        [
            "a turn of 128000 calls",
            "128000 calls, the same program again",
        ],
    ];
    const EFFORT: usize = 8_000_000;
    /// The programs' tables, once the other vCPU may have them.
    static ROOTS: [AtomicU64; PROGRAMS + MANY] = [const { AtomicU64::new(0) }; PROGRAMS + MANY];
    let own = x86::read_cr3();
    // Once, as a hypervisor may want to be asked each time.
    let has_tags = x86::read_cr4() & x86::CR4_PCIDE != 0;
    let round = |roots: &[u64], from: usize, calls: usize| {
        let since = now();
        for (n, &root) in roots.iter().enumerate() {
            turn(from + n, root, calls, has_tags);
        }
        now() - since
    };
    let first = |name, roots: &[u64], from, calls| {
        let mut part = Part::begin(name, roots.len() as u64);
        part.add(round(roots, from, calls));
        part.end();
    };
    if number > 0 {
        meet();
        // SAFETY: the register takes any address in this half, and nobody else uses it any more.
        unsafe { x86::wrmsr(x86::MSR_LSTAR, &raw const case_over as u64) };
        let roots = ROOTS.each_ref().map(|root| root.load(SeqCst));
        // The first vCPU is done with them, and each has an entry of its own for the monitor.
        let slot = (start::image() >> 39 & 511) * 8;
        // SAFETY: the table that this vCPU is on.
        let its = unsafe { heap::reach((own & ADDRESS) + slot).cast::<u64>().read() };
        for root in roots {
            // SAFETY: a table of ours that nobody is on.
            unsafe { heap::reach(root + slot).cast::<u64>().write(its) };
        }
        let (few, many) = roots.split_at(PROGRAMS);
        first(
            "the first turn on another vCPU, of 2560 calls",
            few,
            0,
            2560,
        );
        first("the first turn on another vCPU, of 320 calls", many, 0, 320);
        // SAFETY: what it was.
        unsafe { x86::write_cr3(own) };
        end(number)
    }
    let kernel = own & ADDRESS;
    let (code, library) = (
        frames(KERNEL_PAGES * RELAY_PAGE),
        frames(LIBRARY_PAGES * RELAY_PAGE),
    );
    let at = place(RELAY_AT);
    relay::kernel(Cpu::X86, at, &mut put(at, code));
    let numbers = (KERNEL_PAGES - 1) * RELAY_PAGE;
    pages(kernel, at, code, numbers, TEXT);
    pages(kernel, at + numbers, code + numbers, RELAY_PAGE, DATA);
    relay::library(Cpu::X86, &mut put(LIBRARY, library));
    let mut roots = [0; PROGRAMS + MANY];
    for (n, root) in roots.iter_mut().enumerate() {
        *root = relay_program(n + 1, kernel, library);
    }
    let (few, many) = roots.split_at(PROGRAMS);
    // SAFETY: the register takes any address in this half, and is put back below.
    let call = unsafe { x86::rdmsr(x86::MSR_LSTAR) };
    // SAFETY: as above.
    unsafe { x86::wrmsr(x86::MSR_LSTAR, &raw const case_over as u64) };
    let rounds = |name, roots: &[u64], from, calls| {
        round(roots, from, calls);
        let mut part = Part::begin(name, roots.len() as u64);
        for _ in 0..(EFFORT / calls / roots.len()).clamp(4, 200) {
            part.add(round(roots, from, calls));
        }
        part.end();
    };
    first("the first turn, of 2560 calls", few, 0, 2560);
    for (&calls, [name, again]) in RUNS.iter().zip(NAMES) {
        rounds(name, few, 0, calls);
        let times = (EFFORT / 4 / calls / 5).clamp(4, 1000);
        let mut part = Part::begin(again, times as u64);
        for (n, &root) in few.iter().enumerate().take(5) {
            (0..2).for_each(|_| turn(n, root, calls, has_tags));
            if part.since == (0, 0) {
                part.tell(format_args!("skip 0"));
            }
            let since = now();
            (0..times).for_each(|_| turn(n, root, calls, has_tags));
            part.add(now() - since);
        }
        part.end();
    }
    first("the first turn, of 320 calls", many, 0, 320);
    rounds("a turn of 320 calls, 100 programs", many, 0, 320);
    rounds("a turn of 2560 calls, 100 programs", many, 0, 2560);
    // SAFETY: what it was.
    unsafe { x86::wrmsr(x86::MSR_LSTAR, call) };
    // SAFETY: what it was.
    unsafe { x86::write_cr3(own) };
    for (place, &root) in ROOTS.iter().zip(&roots) {
        place.store(root, SeqCst);
    }
    meet();
    end(number)
}
