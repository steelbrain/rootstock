//! A program reads and writes where the monitor has another vCPU's registers and return stack for that one's programs. ARM has nothing at
//! such an address, so each access is a fault. The monitor for tests says where that is; on any other machine this has nothing to ask.
use core::arch::asm;

use crate::cases::common::{END, PAGE, Program, RET, TEXT, branch, frame_of, run_el0};
use crate::cpu::{Frame, enter, forget, seen, user};
use crate::mmu::{Granule, climb};

/// `ldr x5, [x0]` and `str x5, [x0]`.
const ACCESSES: [u32; 2] = [0xf940_0005, 0xf900_0005];
const DATA_ABORT: u64 = 0x24;
/// From a vCPU's registers on: some of them, what programs may read and the kernel alone, and the two ends of the return stack.
const PLACES: [u64; 7] = [0, 128, 2048, 4096 + 1024, 8192 + 1024, 0x7000, 0x16ff8];

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    let program = Program::new(1);
    let code = [ACCESSES[0], END, ACCESSES[1], END];
    program.code(TEXT, frame_of(0, &code));
    program.go_first();
    forget();
    let Some(at) = window(1) else {
        say!("nobody says where it is");
        return;
    };
    let mut reached = 0;
    for place in PLACES {
        for (way, write) in [(0, 0), (8, 1_u64 << 6)] {
            let mut frame: Frame = user(TEXT + way, at + place, 0);
            enter(&mut frame);
            let is_fault = frame.class() == DATA_ABORT
                && frame.far == at + place
                && frame.esr & 1 << 6 == write;
            reached += u64::from(!is_fault);
        }
    }
    say!(
        "another vCPU's registers: {reached} of {} accesses were no fault",
        2 * PLACES.len()
    );
    wrecks(window(0).unwrap_or(0));
}

/// Where the monitor has a vCPU's registers for programs, if it says so.
pub(crate) fn window(of: u64) -> Option<u64> {
    forget();
    let at: u64;
    // SAFETY: it changes this register alone, or raises an exception, whose handler keeps all.
    unsafe {
        asm!(".inst {ask}", ask = const bare::ASK_WINDOW, inout("x0") of => at, options(nomem, nostack))
    };
    seen().is_none().then_some(at)
}

/// A program writes to its own return stack, everywhere, that it is to go on elsewhere. Only it has anything of that: an exception, where there is
/// nothing to run, and whatever it likes, where there is. The kernel and other programs go on as ever.
fn wrecks(own: u64) {
    const STACK: u64 = 0x7000;
    const PAIRS: u64 = 0x1000;
    // It calls what fills the stack and returns.
    let code = [
        branch(true, 8),
        END,
        0xa881_7801, // stp x1, x30, [x0], #16
        0xf100_0442, // subs x2, x2, #1
        0x54ff_ffc1, // b.ne to the stp
        RET,
    ];
    // It calls what has the host's address of its caller, and adds to it.
    let reads = [branch(true, 8), END, RET];
    let wild = Program::new(2);
    wild.code(TEXT, frame_of(0, &code));
    wild.code(TEXT + PAGE, frame_of(0, &reads));
    let good = Program::new(3);
    good.code(TEXT, frame_of(0, &reads));
    let mut undefined = 0;
    let places = [
        0,
        8,
        TEXT,
        own,
        own + STACK,
        own.wrapping_add(1 << 46),
        (1 << 47) - 1,
        1 << 47,
        u64::MAX,
        0xffff_8000_0000_0000,
    ];
    for to in places {
        wild.go();
        let mut frame: Frame = user(TEXT, own + STACK, to);
        frame.x[2] = PAIRS;
        enter(&mut frame);
        undefined += u64::from(frame.class() == 0);
        good.go();
        for _ in 0..3 {
            run_el0(TEXT, 0, 0);
        }
    }
    say!(
        "its own return stack: {undefined} of {} were undefined",
        places.len()
    );
}
