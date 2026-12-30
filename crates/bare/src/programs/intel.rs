//! PF and AF, two of Intel's flags that Apple's CPUs have beside NZCV for the programs whose kernel sets bit 4 of ACTLR_EL1, for Rosetta.
//!
//! **What sets them**: each pair of lowest bytes, at EL0, in each instruction that sets NZCV by such a pair, against the rules here. The
//! kernel gets those of the last one with the exception.
//!
//! **Whose they are**: one program that has them and one that hasn't change places wherever a timer stops them. Each adds its NZCV up.
//!
//! A CPU that hasn't them keeps the bit 0, as one of Apple's does in a virtual machine. There all has to be as if nobody had asked, and
//! only the remark says so. So no chip can say what is right here: the answers beside this program are what the rules give, and are no
//! recording of one. `cargo xtask referee` only shows on a Mac that the program sees nothing there.
use crate::cpu::{DONE, Frame, SVC, enter, user};
use crate::gic::{self, ENABLE, VIRTUAL, acknowledge, end, mark, set_priority};
use crate::programs::EFFORT;
use crate::programs::regions::Random;

use core::sync::atomic::Ordering::SeqCst;

const ASKS: u64 = 1 << 4;
const N: u64 = 1 << 31;
const Z: u64 = 1 << 30;
const C: u64 = 1 << 29;
const V: u64 = 1 << 28;
/// In NZCV. The exception's register has them 25 bits lower.
const AF: u64 = 1 << 27;
const PF: u64 = 1 << 26;
const LOWER: u32 = 25;
const IRQ: u64 = 0x480;
const TURNS: u64 = 60_000;

fn flags(n: bool, z: bool, c: bool, v: bool, result: u64, af: bool) -> u64 {
    [
        (n, N),
        (z, Z),
        (c, C),
        (v, V),
        ((result as u8).count_ones() % 2 == 0, PF),
        (af, AF),
    ]
    .iter()
    .filter(|(on, _)| *on)
    .fold(0, |all, (_, flag)| all | flag)
}

/// Those of `n + m + carry`, or with `sub` of `n - m` and 1 less without a carry, and the result.
fn sum(sub: bool, n: u64, m: u64, carry: bool) -> (u64, u64) {
    let other = if sub { !m } else { m };
    let whole = u128::from(n) + u128::from(other) + u128::from(carry);
    let result = whole as u64;
    let v = (n ^ result) & (other ^ result) & 1 << 63 != 0;
    let af = (n ^ m ^ result) & 16 != 0;
    let c = whole >> 64 != 0;
    let made = flags(result >> 63 != 0, result == 0, c, v, result, af);
    (made, result)
}

fn and(result: u64) -> u64 {
    flags(result >> 63 != 0, result == 0, false, false, result, false)
}

/// A program, with what the kernel keeps for it.
struct Program {
    frame: Frame,
    asks: u64,
    kept: u64,
}

impl Program {
    /// Runs until the next exception.
    fn go(&mut self, has: bool) {
        set!("actlr_el1", self.asks);
        if has {
            set!("s3_6_c15_c8_3", self.kept);
        }
        enter(&mut self.frame);
        if has {
            self.kept = read!("s3_6_c15_c8_3");
        }
    }
}

pub(crate) fn run() {
    set!("actlr_el1", ASKS);
    let has = read!("actlr_el1") & ASKS != 0;
    say!("# PF and AF: {}", if has { "there" } else { "not there" });
    for asks in [0, ASKS] {
        let shown = if has && asks != 0 { !0 } else { !(PF | AF) };
        let wrong = pairs(has, asks, shown);
        say!("asked for {asks:#x}: {wrong} pairs of bytes with other flags than the rules'");
    }
    turns(has);
    set!("actlr_el1", 0);
}

/// How many pairs of lowest bytes gave something else than the rules say. NZCV has the bits `shown`.
fn pairs(has: bool, asks: u64, shown: u64) -> u32 {
    let at = el0_code!(
        "msr nzcv, x2",
        "adds x9, x0, x1",
        "mrs x10, nzcv",
        "msr nzcv, x2",
        "subs x9, x0, x1",
        "mrs x11, nzcv",
        "msr nzcv, x2",
        "adcs x9, x0, x1",
        "mrs x12, nzcv",
        "msr nzcv, x2",
        "sbcs x9, x0, x1",
        "mrs x13, nzcv",
        "ands x9, x0, x1",
        "mrs x14, nzcv",
        "msr nzcv, x2",
        // It leaves both as they are if Z is clear.
        "ccmp x0, x1, #5, eq",
        "mrs x15, nzcv",
        // cfinv
        ".inst 0xd500401f",
        "mrs x16, nzcv",
        "adds x9, x0, #13"
    );
    let mut random = Random(0x2545_f491_4f6c_dd1d);
    let mut wrong = 0;
    for pair in 0..1 << 16 {
        let mut above = || {
            let some = random.below(1 << 44) as u64;
            (some ^ some << 20) & !0xff
        };
        let n = above() | pair & 0xff;
        let m = above() | pair >> 8;
        let before = (random.below(64) as u64) << 26;
        let mut program = Program {
            frame: user(at, n, m),
            asks,
            kept: 0,
        };
        program.frame.x[2] = before;
        program.go(has);
        let before = before & shown;
        let compared = if before & Z == 0 {
            before & (PF | AF) | 5 << 28
        } else {
            sum(true, n, m, true).0
        };
        let last = sum(false, n, 13, false).0;
        let expected = [
            sum(false, n, m, false).0,
            sum(true, n, m, true).0,
            sum(false, n, m, before & C != 0).0,
            sum(true, n, m, before & C != 0).0,
            and(n & m),
            compared,
            compared ^ C,
        ];
        let frame = &program.frame;
        let given = &frame.x[10..17];
        let is_right = frame.class() == SVC
            && frame.esr & 0xffff == DONE
            && given.iter().eq(expected.map(|flags| flags & shown).iter())
            // SPSR_EL1 has only ARM's own.
            && frame.spsr >> 26 == last >> 28 << 2
            && program.kept == (last & shown & (PF | AF)) >> LOWER;
        wrong += u32::from(!is_right);
    }
    wrong
}

fn turns(has: bool) {
    gic::start();
    gic::join();
    mark(ENABLE, VIRTUAL);
    set_priority(VIRTUAL, 0x40);
    let at = el0_code!(
        "4: adds x0, x0, x1",
        "nop",
        "nop",
        "add x6, x0, x1",
        "mrs x4, nzcv",
        "eor x3, x4, x3, ror #7",
        "subs x1, x1, x0",
        "ccmp x1, x0, #9, hi",
        "nop",
        "mrs x4, nzcv",
        "eor x3, x4, x3, ror #7",
        "sub x5, x5, #1",
        "cbnz x5, 4b"
    );
    let count = TURNS * EFFORT.load(SeqCst);
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut programs = [0, ASKS].map(|asks| {
        let mut frame = user(at, 0x1234_5678_9abc_def1, 0x0fed_cba9_8765_4321);
        frame.x[5] = count;
        Program {
            frame,
            asks,
            kept: 0,
        }
    });
    let mut interrupts = 0;
    let mut is_over = [false; 2];
    let mut now = 0;
    while is_over != [true; 2] {
        now = if is_over[now ^ 1] { now } else { now ^ 1 };
        set!("cntv_tval_el0", 1 + random.below(200) as u64);
        set!("cntv_ctl_el0", 1);
        programs[now].go(has);
        set!("cntv_ctl_el0", 2);
        if programs[now].frame.vector == IRQ {
            let interrupt = acknowledge();
            if interrupt == VIRTUAL {
                end(interrupt);
            }
            interrupts += 1;
        } else {
            is_over[now] = true;
        }
    }
    say!("# {interrupts} interrupts");
    for Program { frame, asks, .. } in &programs {
        let shown = if has && *asks != 0 { !0 } else { !(PF | AF) };
        let [mut a, mut b] = [0x1234_5678_9abc_def1, 0x0fed_cba9_8765_4321_u64];
        let mut all = 0u64;
        for _ in 0..count {
            let (first, new) = sum(false, a, b, false);
            a = new;
            all = first & shown ^ all.rotate_right(7);
            let (mut second, new) = sum(true, b, a, true);
            b = new;
            second = if second & C != 0 && second & Z == 0 {
                sum(true, b, a, true).0
            } else {
                second & (PF | AF) | 9 << 28
            };
            all = second & shown ^ all.rotate_right(7);
        }
        let is_right = frame.class() == SVC && frame.x[3] == all && frame.x[..2] == [a, b];
        let what = if is_right { "right" } else { "wrong" };
        say!("a program that asks for {asks:#x}, among interrupts: {what}");
    }
}
