//! Breakpoints and watchpoints that a debugger has in registers, for EL0: DBGBVR_EL1, DBGBCR_EL1, DBGWVR_EL1 and DBGWCR_EL1.
//!
//! The kernel's part of a debugger here goes on from one as Linux and macOS do: it has them off for one instruction, which is a step. The second vCPU
//! runs the same code and uses the same memory at the same time, with none of its own at first.
use core::fmt;
use core::hint::spin_loop;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use crate::cpu::{Frame, SVC, Told, enter, user};
use crate::mmu::{
    Granule, MEMORY, PXN, READ_ONLY, Tables, USER, UXN, climb, fresh, reach, use_low,
};
use crate::programs::now;
use crate::psci::{cpu_off, off, start};

/// MDSCR_EL1's: a step, and breakpoints and watchpoints.
const STEP: u64 = 1 << 0;
const POINTS: u64 = 1 << 15;
/// SPSR_EL1's: an instruction is to be done before the exception.
const SS: u64 = 1 << 21;
/// Control registers of both kinds: it is on, and for EL1 and EL0.
const ON: u64 = 1 << 0;
const EL1: u64 = 1 << 1;
const EL0: u64 = 1 << 2;
const LOADS: u64 = 1 << 3;
const STORES: u64 = 1 << 4;
/// The class of the exception for each, from EL0.
const BREAKPOINT: u64 = 0x30;
const STEPPED: u64 = 0x32;
const WATCHPOINT: u64 = 0x34;

const PAGE: u64 = 1 << 14;
const CODE: u64 = 0x10_0000_0000;
const OPEN: u64 = CODE + PAGE;
const LATE: u64 = OPEN + 2 * PAGE;
/// What is watched mostly: 8 bytes, with others of their line in front of them.
const WATCHED: u64 = OPEN + 0x1008;
/// The second vCPU counts here.
const COUNTED: u64 = OPEN + PAGE + 0x100;
/// SCTLR_EL1's: EL0 has `DC ZVA`, and the others.
const ZEROES: u64 = 1 << 14;
const CLEANS: u64 = 1 << 26;
/// TCR_EL1.TBI0.
const TAGS: u64 = 1 << 37;
/// The instructions that are copied for each part at most.
const MOST: u64 = 16;

/// An address breakpoint, or none.
fn breakpoint(n: u64, at: u64, control: u64) {
    match n {
        0 => {
            set!("dbgbvr0_el1", at);
            set!("dbgbcr0_el1", control | 0xf << 5);
        }
        _ => {
            set!("dbgbvr1_el1", at);
            set!("dbgbcr1_el1", control | 0xf << 5);
        }
    }
}

/// `select`: which of the bytes behind `at`, a bit each. `mask`: or this many bits of the address don't count.
fn watchpoint(n: u64, at: u64, control: u64, (select, mask): (u64, u64)) {
    let control = control | select << 5 | mask << 24;
    match n {
        0 => {
            set!("dbgwvr0_el1", at);
            set!("dbgwcr0_el1", control);
        }
        _ => {
            set!("dbgwvr1_el1", at);
            set!("dbgwcr1_el1", control);
        }
    }
}

fn none() {
    for n in 0..2 {
        breakpoint(n, 0, 0);
        watchpoint(n, 0, 0, (0, 0));
    }
}

/// What ended a program's code. Of the syndrome only what says that it is this exception, and whether for a store: more is known only to some CPUs.
struct Ended {
    frame: Frame,
    at: u64,
}

/// Whether an exception for a watchpoint may tell this address. Arm's pseudocode leaves open which one it is within an aligned block no larger than
/// that of `DC ZVA`: of those from the access's first byte to the last watched one.
fn may_tell(frame: &Frame, from: u64, last: u64) -> bool {
    let far = frame.far & !(0xff << 56);
    frame.class() != WATCHPOINT || (from.max(last & !63)..=last).contains(&far)
}

impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut frame = self.frame;
        match frame.class() {
            SVC => write!(f, "nothing"),
            WATCHPOINT => {
                let by = ["load", "store"][(frame.esr >> 6 & 1) as usize];
                write!(f, "a {by}")?;
                if frame.elr != self.at || frame.esr & 0x3f != 0x22 {
                    write!(f, " by {}", Told { frame, at: self.at })?;
                }
                Ok(())
            }
            _ => {
                frame.esr &= !(1 << 24);
                write!(f, "{}", Told { frame, at: self.at })
            }
        }
    }
}

/// Copies EL0's code to where EL0 finds it, and gives that address.
fn placed(at: u64, page: u64, part: u64) -> u64 {
    let to = part * MOST * 4;
    for n in (0..MOST * 4).step_by(4) {
        // SAFETY: of this program's code, or right behind the piece that is meant.
        let word =
            unsafe { core::ptr::with_exposed_provenance::<u32>((at + n) as usize).read_volatile() };
        // SAFETY: a page of ours.
        unsafe { reach::<u32>(page + to + n).write_volatile(word) };
        maintain!("dc cvau", reach::<u8>(page + to + n) as u64);
    }
    maintain!("ic ialluis");
    CODE + to
}

/// Goes on from a breakpoint or a watchpoint: one instruction with all of them off.
fn pass(frame: &mut Frame) {
    set!("mdscr_el1", STEP);
    frame.spsr |= SS;
    enter(frame);
    frame.spsr &= !SS;
    set!("mdscr_el1", POINTS);
}

/// Runs a program's code to its end, or for `most` exceptions, and tells of each.
fn walk(what: &str, at: u64, x: [u64; 2], most: u32) {
    let mut frame = user(at, x[0], x[1]);
    for _ in 0..most {
        enter(&mut frame);
        say!("{what}: {}, x0 {:#x}", Ended { frame, at }, frame.x[0]);
        match frame.class() {
            BREAKPOINT | WATCHPOINT => pass(&mut frame),
            _ => break,
        }
        if frame.class() != STEPPED {
            say!("{what}: a step ends in {}", Ended { frame, at });
            break;
        }
    }
}

static ROOT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    let low = Tables::new(Granule::K16);
    let (code, open) = (fresh(1), fresh(2));
    let data = MEMORY | USER | PXN | UXN;
    low.map(CODE, 3, code, MEMORY | READ_ONLY | USER);
    low.map(OPEN, 3, open, data);
    low.map(OPEN + PAGE, 3, open + PAGE, data);
    set!("tcr_el1", read!("tcr_el1") | TAGS);
    use_low(low.root);
    ROOT.store(low.root, SeqCst);
    // The recordings are a hypervisor's guest's, which keeps the lock to itself. So nothing is told of what it does.
    set!("oslar_el1", 0);
    set!("cpacr_el1", 3 << 20);
    set!("sctlr_el1", read!("sctlr_el1") | ZEROES | CLEANS);
    set!("mdscr_el1", POINTS);
    none();
    breakpoints(code);
    is_on(code);
    accesses(code, open);
    bytes(code);
    others_first(code);
    kernels();
    none();
    two(code);
    none();
    set!("mdscr_el1", 0);
}

fn breakpoints(code: u64) {
    let on = ON | EL0;
    let at = el0_code!(
        "mov x0, #2",
        "4: add x0, x0, #8",
        "sub x0, x0, #9",
        "cbnz x0, 4b",
        "svc #1",
        "nop"
    );
    let at = placed(at, code, 0);
    for (what, first, second) in [
        ("none", None, None),
        ("in front", Some(0), None),
        ("in a loop", Some(1), None),
        ("one behind the other", Some(2), Some(1)),
        ("at a branch, and behind it", Some(3), Some(4)),
        ("where it doesn't come to", Some(5), None),
    ] {
        none();
        for (n, word) in [first, second].into_iter().enumerate() {
            if let Some(word) = word {
                breakpoint(n as u64, at + word * 4, on);
            }
        }
        walk(what, at, [0, 0], 9);
    }
    none();
    let at = el0_code!("brk #1");
    let at = placed(at, code, 1);
    breakpoint(1, at, on);
    let mut frame = user(at, 0, 0);
    enter(&mut frame);
    say!("at a brk: {}", Ended { frame, at });
    pass(&mut frame);
    say!("at a brk: a step ends in {}", Ended { frame, at });
    // Nothing can be fetched there, which comes first.
    breakpoint(1, LATE, on);
    walk("at nothing", LATE, [0, 0], 2);
}

/// Each of the bits without which there is none.
fn is_on(code: u64) {
    let at = el0_code!("ldr x0, [x1]", "nop");
    let at = placed(at, code, 2);
    let all = ON | EL0;
    for (what, control, enabled) in [
        ("on", all, POINTS),
        ("off", EL0, POINTS),
        ("for el1", ON | EL1, POINTS),
        ("for both", all | EL1, POINTS),
        ("not enabled", all, 0),
    ] {
        none();
        breakpoint(0, at + 4, control);
        watchpoint(0, WATCHED, control | LOADS | STORES, (0xff, 0));
        set!("mdscr_el1", enabled);
        walk(what, at, [0, WATCHED], 4);
        set!("mdscr_el1", POINTS);
    }
}

/// What came of an access at some places, counted from [`WATCHED`].
struct Row<'a>(&'a [i64], [Option<Came>; 6]);

struct Came {
    ended: Ended,
    is_done: bool,
    is_elsewhere: bool,
}

impl fmt::Display for Row<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for (place, came) in self.0.iter().zip(&self.1) {
            if let Some(came) = came {
                let done = if came.is_done { ", but it is done" } else { "" };
                let told = if came.is_elsewhere {
                    ", but elsewhere"
                } else {
                    ""
                };
                write!(f, " {place:+} {}{done}{told};", came.ended)?;
            }
        }
        Ok(())
    }
}

/// The addresses that were told.
struct Addresses<'a>(&'a Row<'a>);

impl fmt::Display for Addresses<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for (place, came) in self.0.0.iter().zip(&self.0.1) {
            if let Some(Came { ended, .. }) = came
                && ended.frame.class() == WATCHPOINT
            {
                let far = ended.frame.far.wrapping_sub(WATCHED).cast_signed();
                write!(f, " {place:+} {far:+};")?;
            }
        }
        Ok(())
    }
}

/// `x1` has the address. Those that must be aligned aren't tried elsewhere.
fn accesses(code: u64, open: u64) {
    let aligned: &[i64] = &[-16, 0, 8];
    macro_rules! each {
        ($($what:literal, $at:expr;)*) => { [$({
                let places: &[i64] = $at;
                ($what, el0_code!($what), places)
            }),*] };
    }
    let all = each! {
        "ldrb w0, [x1]", &[-1, 0, 7, 8];
        "ldr w0, [x1]", &[-4, -3, 0, 7, 8];
        "ldr x0, [x1]", &[-8, -7, 0, 7, 8];
        "ldp x0, x2, [x1]", &[-16, -15, -8, 0, 7, 8];
        "ldr q0, [x1]", &[-16, -15, -8, 0, 7, 8];
        "ld4 {{v0.16b, v1.16b, v2.16b, v3.16b}}, [x1]", &[-64, -8, 0, 8];
        "ldar x0, [x1]", aligned;
        "ldxr x0, [x1]", aligned;
        "strb w0, [x1]", &[-1, 0, 7, 8];
        "str x0, [x1]", &[-8, -7, 0, 7, 8];
        "stp x0, x2, [x1]", &[-16, -15, -8, 0, 7, 8];
        "str q0, [x1]", &[-16, -15, -8, 0, 7, 8];
        "stlr x0, [x1]", aligned;
        "ldadd x0, x2, [x1]", aligned;
        "swp x0, x2, [x1]", aligned;
        "cas x3, x2, [x1]", aligned;
        "dc zva, x1", &[-72, -8, 0, 16, 56];
        "dc cvac, x1", &[-8, 0];
        "prfm pldl1keep, [x1]", &[0];
    };
    for (n, (what, at, places)) in (0..).zip(all) {
        let at = placed(at, code, 3 + n);
        for (name, kinds) in [
            ("loads", LOADS),
            ("stores", STORES),
            ("both", LOADS | STORES),
        ] {
            none();
            watchpoint(0, WATCHED, ON | EL0 | kinds, (0xff, 0));
            let value = reach::<u64>(open + (WATCHED - OPEN));
            let mut row = Row(places, [const { None }; 6]);
            for (&place, came) in places.iter().zip(&mut row.1) {
                // SAFETY: in a page of ours, to which there is no reference.
                unsafe { value.write_volatile(5) };
                let from = WATCHED.wrapping_add_signed(place);
                let mut frame = user(at, 1, from);
                // What is there, for the `cas`.
                frame.x[3] = 5;
                enter(&mut frame);
                // SAFETY: as above.
                let is_done = frame.class() != SVC && unsafe { value.read_volatile() } != 5;
                // It may be the address in the register, or any of the block.
                let (from, last) = if what.starts_with("dc zva") {
                    (from & !63, from | 63)
                } else {
                    (from, WATCHED + 7)
                };
                *came = Some(Came {
                    ended: Ended { frame, at },
                    is_done,
                    is_elsewhere: !may_tell(&frame, from, last),
                });
            }
            say!("{what}, {name}:{row}");
            say!("# {what}, {name}:{}", Addresses(&row));
        }
    }
}

/// Which bytes the registers name.
fn bytes(code: u64) {
    let at = el0_code!("ldrb w0, [x1]");
    let at = placed(at, code, 22);
    for (what, from, select, mask, places) in [
        ("two in the middle", WATCHED, 0b11000, 0, &[2, 3, 4, 5][..]),
        ("the upper four", WATCHED + 4, 0b1111, 0, &[3, 4, 7, 8]),
        ("one of these", WATCHED + 4, 0b0100, 0, &[5, 6, 7]),
        ("4 KiB", OPEN + 0x1000, 0xff, 12, &[-9, -8, 0xff7, 0xff8]),
        ("16 KiB", OPEN, 0xff, 14, &[-0x1008, 0x2ff7, 0x2ff8]),
    ] {
        none();
        watchpoint(1, from, ON | EL0 | LOADS, (select, mask));
        for &place in places {
            let mut frame = user(at, 0, WATCHED.wrapping_add_signed(place));
            enter(&mut frame);
            let met = frame.class() == WATCHPOINT;
            let is_there = frame.far == WATCHED.wrapping_add_signed(place);
            say!("{what}: {place:+} {met} {}", is_there || !met);
        }
    }
    // Where one is at the end of the first line that is accessed, and one at the start of the next.
    let at = el0_code!("ldp x0, x2, [x1]");
    let at = placed(at, code, 23);
    for from in [0x1038, 0x1040] {
        none();
        watchpoint(0, OPEN + from, ON | EL0 | LOADS, (0xff, 0));
        let mut frame = user(at, 0, OPEN + 0x1038);
        enter(&mut frame);
        let is_right = may_tell(&frame, OPEN + 0x1038, OPEN + from + 7);
        say!("over two lines: {:#x} {is_right}", frame.class());
        say!("# over two lines: at {:#x}", frame.far - OPEN);
    }
    // A tag is no part of an address.
    none();
    watchpoint(0, WATCHED, ON | EL0 | LOADS, (0xff, 0));
    let mut frame = user(at, 0, WATCHED | 0x5a << 56);
    enter(&mut frame);
    let is_right = may_tell(&frame, WATCHED, WATCHED + 7);
    say!("with a tag: {:#x} {is_right}", frame.class());
    say!("# with a tag: at {:#x}", frame.far);
}

/// What an access may not do at all comes before, and what is asked of its address too.
fn others_first(code: u64) {
    let at = el0_code!("ldxr x0, [x1]", "str x2, [x1]");
    let at = placed(at, code, 24);
    none();
    for n in 0..2 {
        let place = [LATE, CODE][n as usize];
        watchpoint(n, place, ON | EL0 | LOADS | STORES, (0xff, 5));
    }
    for (what, to) in [
        ("where nothing is", LATE),
        ("not aligned", CODE + 12),
        ("a load", CODE),
    ] {
        let mut frame = user(at, 0, to);
        enter(&mut frame);
        say!("{what}: {}", Ended { frame, at });
    }
    let mut frame = user(at + 4, 0, CODE);
    enter(&mut frame);
    say!("a store that isn't allowed: {}", Ended { frame, at });
}

/// The kernel's own accesses aren't a program's, those with its rights neither while EL1 hears of none of its own.
fn kernels() {
    none();
    watchpoint(0, WATCHED, ON | EL0 | EL1 | LOADS | STORES, (0xff, 0));
    tried!("a load of el1" => "ldtr x0, [x1]; mov x0, #0", 0, WATCHED);
    tried!("a store of el1" => "sttr x0, [x1]", 0, WATCHED);
}

/// How far the second vCPU is, and what it is told to do.
static STAGE: AtomicU64 = AtomicU64::new(0);
/// The code that both run.
static SHARED: AtomicU64 = AtomicU64::new(0);

fn reached(stage: u64) {
    STAGE.store(stage, SeqCst);
}

/// Ends the program if the other vCPU has been waited for since then for longer than it can take.
fn check(since: u64) {
    if now() - since > 3 * read!("cntfrq_el0") {
        say!(
            "one waits for the other for ever, at {}",
            STAGE.load(SeqCst)
        );
        off();
    }
}

fn await_stage(stage: u64) {
    let since = now();
    while STAGE.load(SeqCst) < stage {
        check(since);
        spin_loop();
    }
}

/// Runs the code that counts, for `times`, and tells how often it stopped, where and with what.
fn count(times: u64) -> (u64, bool) {
    let at = SHARED.load(SeqCst);
    let mut frame = user(at, times, COUNTED);
    let (mut stops, mut is_right) = (0, true);
    loop {
        enter(&mut frame);
        match frame.class() {
            SVC => return (stops, is_right && frame.x[0] == 0),
            BREAKPOINT => is_right &= frame.elr == at + 4,
            WATCHPOINT => is_right &= frame.elr == at && frame.far == COUNTED,
            _ => return (stops, false),
        }
        stops += 1;
        if stops > 4 * times {
            return (stops, false);
        }
        pass(&mut frame);
        is_right &= frame.class() == STEPPED;
    }
}

const TIMES: u64 = 50;

/// Each has its own, whatever the other one runs or changes meanwhile.
fn two(code: u64) {
    let at = el0_code!("ldadd x3, x2, [x1]", "sub x0, x0, #1", "cbnz x0, 2b");
    SHARED.store(placed(at, code, 25), SeqCst);
    let at = SHARED.load(SeqCst);
    start(1);
    await_stage(1);
    say!("beside another: {:?}", count(TIMES));
    breakpoint(0, at + 4, ON | EL0);
    say!("a breakpoint: {:?}", count(TIMES));
    watchpoint(0, COUNTED, ON | EL0 | STORES, (0xff, 0));
    say!("and a watchpoint: {:?}", count(TIMES));
    none();
    reached(2);
    await_stage(3);
    say!("while the other has them: {:?}", count(TIMES));
    reached(4);
    await_stage(5);
}

pub(crate) fn other() -> ! {
    set!("tcr_el1", read!("tcr_el1") | TAGS);
    use_low(ROOT.load(SeqCst));
    set!("oslar_el1", 0);
    set!("mdscr_el1", POINTS);
    none();
    reached(1);
    let (mut stops, mut is_right) = (0, true);
    let since = now();
    while STAGE.load(SeqCst) < 2 {
        check(since);
        let done = count(TIMES);
        stops += done.0;
        is_right &= done.1;
    }
    say!("the other one, with none: {:?}", (stops, is_right));
    breakpoint(1, SHARED.load(SeqCst) + 4, ON | EL0);
    watchpoint(1, COUNTED, ON | EL0 | LOADS, (0xff, 0));
    say!("the other one, with both: {:?}", count(TIMES));
    reached(3);
    let since = now();
    while STAGE.load(SeqCst) < 4 {
        check(since);
        let (stops, was_right) = count(TIMES);
        is_right &= was_right && stops == 2 * TIMES;
    }
    say!("the other one, as long as they are there: {is_right}");
    none();
    set!("mdscr_el1", 0);
    reached(5);
    cpu_off();
}
