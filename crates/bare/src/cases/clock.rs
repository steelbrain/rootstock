//! One time for all vCPUs: each reads the counter behind what it has seen of the others' readings, and none may be before those. First their kernel
//! does, then a program. Half of the time a vCPU sleeps for a moment every some hundred readings, so that the host takes its CPU away: on a host whose
//! own counters stand apart it comes back with another distance to the others. And what one reading takes, in the kernel and in a program.
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use crate::cases::common::{
    Cost, DATA, END, Line, Program, TEXT, first, frame_of, run_el0, together,
};
use crate::cases::now;
use crate::gic::{self, NONE, VIRTUAL, acknowledge, end};
use crate::mmu::{Granule, climb, fresh, reach};
use crate::programs::EFFORT;
use crate::psci::cpu_off;

const CPUS: u64 = 4;
/// Readings of each vCPU in each part, for each unit of effort, and how many lie between two sleeps.
const READINGS: u64 = 50_000;
const ROUND: u64 = 200;

/// The address of the last reading that somebody has told the others of, and what `TTBR0_EL1` is for the program.
static TOLD: Line = Line::new();
static ROOT: Line = Line::new();
static DONE: Line = Line::new();
static READY: Line = Line::new();
/// Of the kernel's readings and of a program's: how many were before the one that had been told, and by how many ticks at most.
static BACK: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];
/// How many sleeps ended before their time.
static EARLY: Line = Line::new();

/// `x0` readings, each behind what is at `x1`, which it then replaces. It gives how many were before that in bits 40 and up, and below by how much at most.
const READS: [u32; 16] = [
    0xd280_0005, // mov x5, #0
    0xd280_0006, // mov x6, #0
    0xc8df_fc22, // 1: ldar x2, [x1]
    0xd503_3fdf, // isb
    0xd53b_e043, // mrs x3, cntvct_el0
    0xeb03_0044, // subs x4, x2, x3
    0x5400_00a9, // b.ls 2f
    0x9100_04a5, // add x5, x5, #1
    0xeb06_009f, // cmp x4, x6
    0x9a86_8086, // csel x6, x4, x6, hi
    0x1400_0002, // b 3f
    0xc89f_fc23, // 2: stlr x3, [x1]
    0xf100_0400, // 3: subs x0, x0, #1
    0x54ff_fea1, // b.ne 1b
    0xaa05_a0c0, // orr x0, x6, x5, lsl #40
    END,
];
/// `x0` readings and nothing else.
const ALONE: [u32; 5] = [
    0xd503_3fdf, // 1: isb
    0xd53b_e043, // mrs x3, cntvct_el0
    0xf100_0400, // subs x0, x0, #1
    0x54ff_ffa1, // b.ne 1b
    END,
];
const ALONE_AT: u64 = 0x100;

/// Sleeps until the counter gets there. Interrupts are masked all the time, so the one that ends it is taken here.
fn sleep(until: u64) {
    set!("cntv_cval_el0", until);
    set!("cntv_ctl_el0", 1);
    loop {
        // SAFETY: only waits for an interrupt.
        unsafe { asm!("dsb sy", "wfi", "isb") };
        let interrupt = acknowledge();
        if interrupt < NONE {
            set!("cntv_ctl_el0", 0);
            end(interrupt);
        }
        if interrupt == VIRTUAL {
            return;
        }
    }
}

/// The kernel's readings, as the program's in [`READS`].
fn reads(readings: u64, told: &AtomicU64) -> u64 {
    let (mut times, mut most) = (0, 0);
    for _ in 0..readings {
        let before = told.load(SeqCst);
        let now = now();
        if now < before {
            times += 1;
            most = before.wrapping_sub(now).max(most);
        } else {
            told.store(now, SeqCst);
        }
    }
    most | times << 40
}

fn part(by_program: bool, sleeps: bool, told: &AtomicU64) {
    for n in 0..READINGS * EFFORT.load(SeqCst).max(1) / ROUND {
        if sleeps {
            // 20 us to 1.3 ms: KVM waits some 200 us for a vCPU before it gives its CPU away.
            let until = now() + 480 * (1 + n % 64);
            sleep(until);
            EARLY.add((now() < until).into());
        }
        let back = match by_program {
            true => run_el0(TEXT, ROUND, DATA),
            false => reads(ROUND, told),
        };
        let [times, most] = &BACK[usize::from(by_program)];
        times.fetch_add(back >> 40, SeqCst);
        most.fetch_max(back & ((1 << 40) - 1), SeqCst);
    }
}

fn each() {
    gic::join();
    gic::mark(gic::ENABLE, VIRTUAL);
    first(ROOT.get());
    // Programs may read it.
    set!("cntkctl_el1", 1 << 1);
    // SAFETY: a frame of the case's own, for good, and all use is by atomics.
    let told = unsafe { AtomicU64::from_ptr(TOLD.get() as *mut u64) };
    for (at, (by_program, sleeps)) in [(false, false), (false, true), (true, false), (true, true)]
        .into_iter()
        .enumerate()
    {
        READY.add(1);
        READY.wait_for(|n| n >= (at as u64 + 1) * CPUS);
        part(by_program, sleeps, told);
        DONE.add(1);
        DONE.wait_for(|n| n >= (at as u64 + 1) * CPUS);
    }
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    gic::start();
    let program = Program::new(1);
    let code = frame_of(0, &READS);
    crate::cases::common::write(code + ALONE_AT, &ALONE);
    program.code(TEXT, code);
    let told = fresh(1);
    program.data(DATA, told);
    TOLD.set(reach::<u64>(told) as u64);
    ROOT.set(program.root());
    together(CPUS);
    each();
    for (who, back) in ["the kernel", "a program"].into_iter().zip(&BACK) {
        let [times, most] = back.each_ref().map(|n| n.load(SeqCst));
        say!(
            "{} readings by {who} on {CPUS} vCPUs: {times} before one that another vCPU had told, by {} ns at most",
            2 * CPUS * READINGS * EFFORT.load(SeqCst).max(1),
            most * 125 / 3
        );
    }
    say!("{} sleeps ended before their time", EARLY.get());
    const MANY: u64 = 20_000;
    Cost::of(MANY, |_| {
        (0..MANY).for_each(|_| _ = now());
    })
    .say(format_args!("a reading by the kernel"));
    Cost::of(MANY, |_| _ = run_el0(TEXT + ALONE_AT, MANY, 0))
        .say(format_args!("a reading by a program"));
}

pub(crate) fn other() -> ! {
    each();
    cpu_off()
}
