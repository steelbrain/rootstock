//! A store-exclusive where something came between it and its load-exclusive. A unit may do it by the value alone if nothing that the CPU and
//! the memory hold as it comes is made of what was loaded by way of the value that the load-exclusive read: by an address that hangs on it.
//! Whether something is, is asked here of small programs by running them, with the instructions done by this file alone: once as they are,
//! again with the load-exclusive reading something else, which shows whose addresses hang on it, and again with one of those loads
//! reading something else.
//!
//! The second test has another CPU store something in the middle.
//!
//! `DEPENDS=500 DEPENDS_FIRST=20` takes the 21st to the 520th page of such programs; the page of one that goes wrong is its number divided by
//! 4096, and `DEPENDS_AT`, as it says, makes the same of it again. The usual number is a second's.
//!
//! Not in these programs: SVE; vector loads and stores of several registers, or of lanes smaller than 8 bytes; accesses with SP as their base; FPCR;
//! accesses that aren't aligned; a store-exclusive to where the program itself stored since its load-exclusive, where CPUs differ;
//! pairs with a page's end in between; other CPUs on threads of their own, which `litmus` has.
#![cfg(target_arch = "x86_64")]

mod several;

use std::collections::BTreeMap;
use std::env;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

use run_user::features;
use state::{Cpu, Flags, Plan, to_arm};
use unit::FlagsAt;

use several::{CODE_AT, Machine, Meanwhile, starting_at};

struct Random(u64);

impl Random {
    fn new(number: u64) -> Random {
        let mut random = Random(
            (number | 1 << 63)
                .wrapping_add(1)
                .wrapping_mul(0x9e37_79b9_7f4a_7c15),
        );
        random.next();
        random
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, end: u32) -> u32 {
        ((self.next() >> 32) % u64::from(end)) as u32
    }

    fn one_in(&mut self, count: u32) -> bool {
        self.below(count) == 0
    }

    fn of<T: Copy>(&mut self, some: &[T]) -> T {
        some[self.below(some.len() as u32) as usize]
    }
}

/// The programs' memory: 64 words, of which the first four are what pairs are done at.
const WORDS: usize = 64;
const BYTES: u64 = WORDS as u64 * 8;

#[repr(align(1024))]
struct Shared([AtomicU64; WORDS]);

/// The programs' memory, with nothing for 4 GiB on each side: one that leaves it is stopped there, and says which it is. What a number's
/// program is hangs on the address, which is another one in each run but for `DEPENDS_AT`.
#[expect(clippy::unwrap_used, reason = "a helper of the tests here")]
fn apart() -> &'static Shared {
    const AROUND: usize = 4 << 30;
    const PAGE: usize = 1 << 12;
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
    let wanted = number("DEPENDS_AT").map_or(null_mut(), |at| (at as usize - AROUND) as *mut _);
    // SAFETY: new memory where there is room, which nobody gives back.
    let all = unsafe { libc::mmap(wanted, 2 * AROUND, libc::PROT_NONE, flags, -1, 0) };
    assert_ne!(all, libc::MAP_FAILED);
    let shared = all.wrapping_byte_add(AROUND);
    // SAFETY: a page in the middle of it.
    let opened = unsafe { libc::mprotect(shared, PAGE, libc::PROT_READ | libc::PROT_WRITE) };
    assert_eq!(opened, 0);
    // SAFETY: a page of zeros, for as long as the process lives.
    unsafe { shared.cast::<Shared>().as_ref() }.unwrap()
}

/// Says which program it was if the test ends in it: its number, where its unit is interrupted, and what another CPU changes.
struct Running<'a>(u64, &'a Program, Option<u64>, (u64, u64));

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let Running(number, program, interrupt, change) = self;
        if std::thread::panicking() {
            let at = program.arm.x[0];
            println!(
                "in program {number}, DEPENDS_AT={at}, interrupt {interrupt:?}, change {change:x?}"
            );
            for op in &program.ops {
                println!("  {:08x} {op:?}", op.word());
            }
            println!("  began {:x?}", program.arm);
        }
    }
}

/// How an address is made of its base and a number.
#[derive(Clone, Copy, Debug, PartialEq)]
enum By {
    /// Without a change of the base.
    Offset,
    Unscaled,
    Pre,
    Post,
    /// The number is a register's.
    Register,
}

/// Registers are 0 to 30, and 31 is none. A size is the logarithm of the bytes.
#[derive(Clone, Copy, Debug)]
enum Op {
    LoadExclusive {
        size: u32,
        t: u32,
        n: u32,
        first: bool,
    },
    StoreExclusive {
        size: u32,
        s: u32,
        t: u32,
        n: u32,
    },
    LoadTwo {
        size: u32,
        t: u32,
        u: u32,
        n: u32,
    },
    StoreTwo {
        size: u32,
        s: u32,
        t: u32,
        u: u32,
        n: u32,
    },
    Clear,
    /// `opc`: 1 for zeros in front, 2 for the sign up to 64 bits.
    Load {
        size: u32,
        opc: u32,
        t: u32,
        n: u32,
        by: By,
        number: i32,
    },
    Store {
        size: u32,
        t: u32,
        n: u32,
        by: By,
        number: i32,
    },
    Pair {
        wide: bool,
        load: bool,
        t: u32,
        u: u32,
        n: u32,
        by: By,
        number: i32,
    },
    LoadAcquire {
        size: u32,
        t: u32,
        n: u32,
    },
    LoadVector {
        t: u32,
        n: u32,
        number: i32,
        whole: bool,
    },
    StoreVector {
        t: u32,
        n: u32,
        number: i32,
    },
    /// Adds, exchanges, or compares and exchanges 8 bytes.
    Atomic {
        kind: u32,
        s: u32,
        t: u32,
        n: u32,
    },
    /// `kind`: add, adds, sub, subs.
    Add {
        wide: bool,
        kind: u32,
        d: u32,
        n: u32,
        m: u32,
        shift: u32,
    },
    AddNumber {
        wide: bool,
        kind: u32,
        d: u32,
        n: u32,
        number: u32,
    },
    /// `kind`: and, orr, eor, ands, and the same four with the second one inverted.
    Logic {
        wide: bool,
        kind: u32,
        d: u32,
        n: u32,
        m: u32,
        shift: u32,
    },
    /// The bits from 3 to 8, or the lowest ones.
    Mask {
        d: u32,
        n: u32,
        bits: Option<u32>,
    },
    Move {
        d: u32,
        number: u32,
        kept: bool,
    },
    /// `kind`: with the sign, into what is there, with zeros.
    Bits {
        kind: u32,
        d: u32,
        n: u32,
        r: u32,
        s: u32,
    },
    Extract {
        d: u32,
        n: u32,
        m: u32,
        by: u32,
    },
    Multiply {
        d: u32,
        n: u32,
        m: u32,
        a: u32,
        minus: bool,
    },
    High {
        d: u32,
        n: u32,
        m: u32,
    },
    Divide {
        d: u32,
        n: u32,
        m: u32,
    },
    ShiftBy {
        d: u32,
        n: u32,
        m: u32,
        right: bool,
    },
    /// `kind`: as in the instruction: rbit, rev, clz.
    One {
        kind: u32,
        d: u32,
        n: u32,
    },
    /// `kind`: csel, csinc, csinv, csneg.
    Select {
        kind: u32,
        d: u32,
        n: u32,
        m: u32,
        cond: u32,
    },
    Carry {
        minus: bool,
        flags: bool,
        d: u32,
        n: u32,
        m: u32,
    },
    /// `m` is a number if `is_number`.
    CompareIf {
        minus: bool,
        n: u32,
        m: u32,
        is_number: bool,
        cond: u32,
        nzcv: u32,
    },
    ReadFlags {
        t: u32,
    },
    WriteFlags {
        t: u32,
    },
    ReadThread {
        t: u32,
    },
    WriteThread {
        t: u32,
    },
    /// Between general and vector registers, the low or the high half.
    ToVector {
        d: u32,
        n: u32,
        high: bool,
    },
    FromVector {
        d: u32,
        n: u32,
        high: bool,
    },
    /// Two words each: a sum, or a copy.
    Vectors {
        d: u32,
        n: u32,
        m: u32,
        copy: bool,
    },
    /// SP, and from there.
    ToStack {
        n: u32,
    },
    FromStack {
        d: u32,
    },
    /// Of a vector register the lower half, or the upper one. The other stays.
    LoadLane {
        t: u32,
        n: u32,
        high: bool,
    },
    /// FPSR.
    ReadStatus {
        t: u32,
    },
    CompareDoubles {
        n: u32,
        m: u32,
    },
    Nothing(u32),
    /// Distances in instructions.
    Go {
        by: i32,
    },
    Call,
    GoIf {
        cond: u32,
        by: i32,
    },
    /// If it is zero, or not.
    GoZero {
        wide: bool,
        not: bool,
        t: u32,
        by: i32,
    },
    GoBit {
        set: bool,
        t: u32,
        bit: u32,
        by: i32,
    },
}

fn way(by: By) -> u32 {
    match by {
        By::Post => 1,
        By::Pre => 3,
        _ => 0,
    }
}

impl Op {
    fn word(self) -> u32 {
        use Op::*;
        let nd = |n: u32, d: u32| n << 5 | d;
        let access = |size: u32, opc: u32, by: By, number: i32, n: u32, t: u32| {
            let all = size << 30 | opc << 22 | nd(n, t);
            all | match by {
                By::Offset => 0x3900_0000 | (number as u32 >> size) << 10,
                By::Register => 0x3820_6800 | (number as u32) << 16,
                _ => 0x3800_0000 | (number as u32 & 0x1ff) << 12 | way(by) << 10,
            }
        };
        let near = |by: i32| (by as u32 & 0x7_ffff) << 5;
        match self {
            LoadExclusive { size, t, n, first } => {
                size << 30 | 0x085f_7c00 | u32::from(first) << 15 | nd(n, t)
            }
            StoreExclusive { size, s, t, n } => size << 30 | 0x0800_7c00 | s << 16 | nd(n, t),
            LoadTwo { size, t, u, n } => size << 30 | 0x087f_0000 | u << 10 | nd(n, t),
            StoreTwo { size, s, t, u, n } => {
                size << 30 | 0x0820_0000 | s << 16 | u << 10 | nd(n, t)
            }
            Clear => 0xd503_3f5f,
            Load {
                size,
                opc,
                t,
                n,
                by,
                number,
            } => access(size, opc, by, number, n, t),
            Store {
                size,
                t,
                n,
                by,
                number,
            } => access(size, 0, by, number, n, t),
            Pair {
                wide,
                load,
                t,
                u,
                n,
                by,
                number,
            } => {
                let scale = if wide { 3 } else { 2 };
                let way = match by {
                    By::Post => 1,
                    By::Pre => 3,
                    _ => 2,
                };
                u32::from(wide) << 31
                    | 0x2800_0000
                    | way << 23
                    | u32::from(load) << 22
                    | ((number >> scale) as u32 & 0x7f) << 15
                    | u << 10
                    | nd(n, t)
            }
            LoadAcquire { size, t, n } => size << 30 | 0x08df_fc00 | nd(n, t),
            LoadVector {
                t,
                n,
                number,
                whole: false,
            } => 0xfd40_0000 | (number as u32 / 8) << 10 | nd(n, t),
            LoadVector {
                t,
                n,
                number,
                whole: true,
            } => 0x3dc0_0000 | (number as u32 / 16) << 10 | nd(n, t),
            StoreVector { t, n, number } => 0xfd00_0000 | (number as u32 / 8) << 10 | nd(n, t),
            Atomic { kind, s, t, n } => {
                [0xf820_0000, 0xf820_8000, 0xc8a0_7c00][kind as usize] | s << 16 | nd(n, t)
            }
            Add {
                wide,
                kind,
                d,
                n,
                m,
                shift,
            } => {
                u32::from(wide) << 31 | kind << 29 | 0x0b00_0000 | m << 16 | shift << 10 | nd(n, d)
            }
            AddNumber {
                wide,
                kind,
                d,
                n,
                number,
            } => u32::from(wide) << 31 | kind << 29 | 0x1100_0000 | number << 10 | nd(n, d),
            Logic {
                wide,
                kind,
                d,
                n,
                m,
                shift,
            } => {
                u32::from(wide) << 31
                    | (kind & 3) << 29
                    | 0x0a00_0000
                    | (kind >> 2) << 21
                    | m << 16
                    | shift << 10
                    | nd(n, d)
            }
            Mask { d, n, bits: None } => 0x9240_0000 | 61 << 16 | 5 << 10 | nd(n, d),
            Mask {
                d,
                n,
                bits: Some(bits),
            } => 0x9240_0000 | (bits - 1) << 10 | nd(n, d),
            Move {
                d,
                number,
                kept: false,
            } => 0xd280_0000 | number << 5 | d,
            Move {
                d,
                number,
                kept: true,
            } => 0xf2a0_0000 | number << 5 | d,
            Bits { kind, d, n, r, s } => 0x9340_0000 | kind << 29 | r << 16 | s << 10 | nd(n, d),
            Extract { d, n, m, by } => 0x93c0_0000 | m << 16 | by << 10 | nd(n, d),
            Multiply { d, n, m, a, minus } => {
                0x9b00_0000 | m << 16 | u32::from(minus) << 15 | a << 10 | nd(n, d)
            }
            High { d, n, m } => 0x9bc0_7c00 | m << 16 | nd(n, d),
            Divide { d, n, m } => 0x9ac0_0800 | m << 16 | nd(n, d),
            ShiftBy { d, n, m, right } => 0x9ac0_2000 | u32::from(right) << 10 | m << 16 | nd(n, d),
            One { kind, d, n } => 0xdac0_0000 | kind << 10 | nd(n, d),
            Select {
                kind,
                d,
                n,
                m,
                cond,
            } => {
                0x9a80_0000 | (kind >> 1) << 30 | (kind & 1) << 10 | m << 16 | cond << 12 | nd(n, d)
            }
            Carry {
                minus,
                flags,
                d,
                n,
                m,
            } => 0x9a00_0000 | u32::from(minus) << 30 | u32::from(flags) << 29 | m << 16 | nd(n, d),
            CompareIf {
                minus,
                n,
                m,
                is_number,
                cond,
                nzcv,
            } => {
                0xba40_0000
                    | u32::from(minus) << 30
                    | m << 16
                    | cond << 12
                    | u32::from(is_number) << 11
                    | nd(n, nzcv)
            }
            ReadFlags { t } => 0xd53b_4200 | t,
            WriteFlags { t } => 0xd51b_4200 | t,
            ReadThread { t } => 0xd53b_d040 | t,
            WriteThread { t } => 0xd51b_d040 | t,
            ToVector { d, n, high: false } => 0x9e67_0000 | nd(n, d),
            ToVector { d, n, high: true } => 0x4e18_1c00 | nd(n, d),
            FromVector { d, n, high: false } => 0x9e66_0000 | nd(n, d),
            FromVector { d, n, high: true } => 0x4e18_3c00 | nd(n, d),
            Vectors {
                d,
                n,
                m,
                copy: false,
            } => 0x4ee0_8400 | m << 16 | nd(n, d),
            Vectors {
                d, n, copy: true, ..
            } => 0x4ea0_1c00 | n << 16 | nd(n, d),
            ToStack { n } => 0x9100_001f | n << 5,
            FromStack { d } => 0x9100_03e0 | d,
            LoadLane { t, n, high } => 0x0d40_8400 | u32::from(high) << 30 | nd(n, t),
            ReadStatus { t } => 0xd53b_4420 | t,
            CompareDoubles { n, m } => 0x1e60_2000 | m << 16 | n << 5,
            Nothing(word) => word,
            Go { by } => 0x1400_0000 | by as u32 & 0x3ff_ffff,
            Call => 0x9400_0001,
            GoIf { cond, by } => 0x5400_0000 | near(by) | cond,
            GoZero { wide, not, t, by } => {
                u32::from(wide) << 31 | 0x3400_0000 | u32::from(not) << 24 | near(by) | t
            }
            GoBit { set, t, bit, by } => {
                (bit >> 5) << 31
                    | 0x3600_0000
                    | u32::from(set) << 24
                    | (bit & 31) << 19
                    | (by as u32 & 0x3fff) << 5
                    | t
            }
        }
    }
}

/// A CPU as this file knows it.
#[derive(Clone, Debug, PartialEq)]
struct Arm {
    x: [u64; 32],
    v: [u128; 4],
    nzcv: u32,
    /// FPSR, of which only a comparison of a signalling NaN writes a bit here.
    status: u32,
    stack: u64,
    thread: u64,
    /// In words from the program's first.
    pc: i64,
    /// What a pair was begun at, its size, and its number among all.
    open: Option<(u64, u32, usize)>,
    memory: [u64; WORDS],
    /// Behind the memory there is something else at each address, which only programs with another value come to.
    other: BTreeMap<u64, u8>,
}

/// A store-exclusive that stored.
#[derive(Clone, Debug, PartialEq)]
struct Stored {
    /// Which load-exclusive began it.
    began: usize,
    at: u64,
    size: u32,
    value: u128,
    /// All that the CPU and the memory held as it came.
    held: Box<Arm>,
    /// By which instructions it came here.
    way: u64,
}

/// A load that is no exclusive one.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Load {
    /// Which exclusive pair was open.
    open: Option<usize>,
    at: u64,
    /// By which instructions it came here, and to which.
    way: (u64, i64),
}

/// What a run came to.
#[derive(Default)]
struct Seen {
    stored: Vec<Stored>,
    loads: Vec<Load>,
    /// How many loads there were before each step.
    at_loads: Vec<usize>,
    /// How many store-exclusives there were.
    ends: usize,
    /// An access was outside the memory.
    is_astray: bool,
    /// The program stored to a pair's address between its two halves. CPUs differ in whether the store-exclusive then stores, and here
    /// it doesn't if the value is another one. A loop that ends by one of the two alone may go anywhere by the other.
    is_either: bool,
    /// It came to its end.
    ended: bool,
}

impl Seen {
    /// It stays in its memory on every CPU.
    fn stays(&self) -> bool {
        !self.is_astray && !self.is_either
    }
}

/// What a load is to read in place of what is there: which load, which half of a pair, and by what bits it differs.
type Other = (Which, u32, u64);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Which {
    Exclusive(usize),
    Plain(usize),
}

/// What another CPU does meanwhile: before which step it stores what into which of the memory's words, having changed the pair's own word
/// and put it back.
#[derive(Clone, Copy, Debug)]
struct Change<'a> {
    before: usize,
    word: usize,
    value: u64,
    /// The loads that came sooner, but read that already.
    newer: &'a [usize],
    /// Which store-exclusive fails for it, of all.
    fails: Option<usize>,
}

struct Run<'a> {
    change: Option<Change<'a>>,
    steps: usize,
    /// Store-exclusives so far.
    ends: usize,
    /// The program has stored to what the open pair is about.
    is_over_pair: bool,
    arm: Arm,
    base: u64,
    ops: &'a [Op],
    other: Option<Other>,
    began: usize,
    way: u64,
    seen: Seen,
}

fn low(value: u64, size: u32) -> u64 {
    if size == 3 {
        value
    } else {
        value & ((1 << (8 << size)) - 1)
    }
}

impl Run<'_> {
    fn byte(&mut self, at: u64) -> u8 {
        let from = at.wrapping_sub(self.base);
        if from < BYTES {
            return (self.arm.memory[from as usize / 8] >> (from % 8 * 8)) as u8;
        }
        self.seen.is_astray = true;
        let made = (at.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as u8;
        self.arm.other.get(&at).copied().unwrap_or(made)
    }

    fn read(&mut self, at: u64, size: u32) -> u64 {
        (0..1 << size).fold(0, |all, n| {
            all | u64::from(self.byte(at.wrapping_add(n))) << (8 * n)
        })
    }

    fn write(&mut self, at: u64, size: u32, value: u64) {
        if let Some((its, its_size, _)) = self.arm.open {
            // One begins inside the other.
            self.is_over_pair |=
                at.wrapping_sub(its) < 1 << its_size || its.wrapping_sub(at) < 1 << size;
        }
        for n in 0..1 << size {
            let (at, byte) = (at.wrapping_add(n), (value >> (8 * n)) as u8);
            let from = at.wrapping_sub(self.base);
            if from < BYTES {
                let (word, by) = (&mut self.arm.memory[from as usize / 8], from % 8 * 8);
                *word = *word & !(0xff << by) | u64::from(byte) << by;
            } else {
                self.seen.is_astray = true;
                self.arm.other.insert(at, byte);
            }
        }
    }

    /// A load's words, each `size` large. That of the other run differs by some bits.
    fn load<const N: usize>(&mut self, at: u64, size: u32) -> [u64; N] {
        let which = self.seen.loads.len();
        self.seen.loads.push(Load {
            open: self.arm.open.map(|(.., began)| began),
            at,
            way: (self.way, self.arm.pc),
        });
        if let Some(change) = self.change
            && change.newer.contains(&which)
        {
            let was = std::mem::replace(&mut self.arm.memory[change.word], change.value);
            let values = self.values(Which::Plain(which), at, size);
            self.arm.memory[change.word] = was;
            return values;
        }
        self.values(Which::Plain(which), at, size)
    }

    fn values<const N: usize>(&mut self, which: Which, at: u64, size: u32) -> [u64; N] {
        core::array::from_fn(|n| {
            let value = self.read(at.wrapping_add((n as u64) << size), size);
            match self.other {
                Some((load, half, bits)) if load == which && half as usize == n % 2 => {
                    low(value ^ bits, size)
                }
                _ => value,
            }
        })
    }

    fn get(&self, register: u32) -> u64 {
        self.arm.x[register as usize]
    }

    fn set(&mut self, register: u32, value: u64) {
        if register != 31 {
            self.arm.x[register as usize] = value;
        }
    }

    fn set_as(&mut self, register: u32, value: u64, wide: bool) {
        self.set(register, low(value, if wide { 3 } else { 2 }));
    }

    fn holds(&self, cond: u32) -> bool {
        let [v, c, z, n] = [0, 1, 2, 3].map(|bit| self.arm.nzcv >> bit & 1 != 0);
        let holds = match cond >> 1 {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => c && !z,
            5 => n == v,
            6 => n == v && !z,
            _ => return true,
        };
        holds != (cond & 1 != 0)
    }

    fn sum(&mut self, a: u64, b: u64, carry: bool, wide: bool, flags: bool) -> u64 {
        let size = if wide { 3 } else { 2 };
        let top = if wide { 63 } else { 31 };
        let (a, b) = (low(a, size), low(b, size));
        let all = u128::from(a) + u128::from(b) + u128::from(carry);
        let sum = low(all as u64, size);
        if flags {
            let n = (sum >> top) as u32 & 1;
            let v = ((a ^ sum) & (b ^ sum)) >> top & 1;
            let c = (all >> (top + 1)) as u32 & 1;
            self.arm.nzcv = n << 3 | u32::from(sum == 0) << 2 | c << 1 | v as u32;
        }
        sum
    }

    /// The address of an access, and the base after it.
    fn address(&mut self, n: u32, by: By, number: i32) -> u64 {
        let base = self.get(n);
        let there = base.wrapping_add(i64::from(number) as u64);
        match by {
            By::Offset | By::Unscaled => there,
            By::Register => base.wrapping_add(self.get(number as u32)),
            By::Pre => {
                self.set(n, there);
                there
            }
            By::Post => {
                self.set(n, there);
                base
            }
        }
    }

    fn store_exclusive(&mut self, at: u64, size: u32, s: u32, value: u128) {
        let held = Box::new(self.arm.clone());
        let open = self.arm.open.take();
        self.ends += 1;
        let fails = self.change.and_then(|change| change.fails) == Some(self.ends - 1);
        let open = open.filter(|&(its, its_size, _)| its == at && its_size == size && !fails);
        let Some((_, _, began)) = open else {
            self.set(s, 1);
            return;
        };
        self.seen.is_either |= self.is_over_pair;
        self.seen.stored.push(Stored {
            began,
            at,
            size,
            value,
            held,
            way: self.way,
        });
        self.write(at, size.min(3), value as u64);
        if size == 4 {
            self.write(at + 8, 3, (value >> 64) as u64);
        }
        self.set(s, 0);
    }

    fn step(&mut self) {
        use Op::*;
        let op = self.ops[self.arm.pc as usize];
        let mut to = self.arm.pc + 1;
        match op {
            LoadExclusive { size, t, n, .. } => {
                let at = self.get(n);
                let [value] = self.values(Which::Exclusive(self.began), at, size);
                self.begin(at, size);
                self.set(t, value);
            }
            StoreExclusive { size, s, t, n } => {
                let value = low(self.get(t), size);
                self.store_exclusive(self.get(n), size, s, value.into());
            }
            LoadTwo { size, t, u, n } => {
                let at = self.get(n);
                let [one, two] = self.values(Which::Exclusive(self.began), at, size);
                self.begin(at, size + 1);
                self.set(t, one);
                self.set(u, two);
            }
            StoreTwo { size, s, t, u, n } => {
                let [one, two] = [t, u].map(|register| u128::from(low(self.get(register), size)));
                self.store_exclusive(self.get(n), size + 1, s, one | two << (8 << size));
            }
            Clear => self.arm.open = None,
            Load {
                size,
                opc,
                t,
                n,
                by,
                number,
            } => {
                let at = self.address(n, by, number);
                let [value] = self.load(at, size);
                let by = 64 - (8 << size);
                let signed = ((value << by) as i64 >> by) as u64;
                self.set(t, if opc == 2 { signed } else { value });
            }
            Store {
                size,
                t,
                n,
                by,
                number,
            } => {
                let value = self.get(t);
                let at = self.address(n, by, number);
                self.write(at, size, value);
            }
            Pair {
                wide,
                load,
                t,
                u,
                n,
                by,
                number,
            } => {
                let size = if wide { 3 } else { 2 };
                let values = [t, u].map(|register| self.get(register));
                let at = self.address(n, by, number);
                if load {
                    let [one, two] = self.load(at, size);
                    self.set(t, one);
                    self.set(u, two);
                } else {
                    self.write(at, size, values[0]);
                    self.write(at.wrapping_add(1 << size), size, values[1]);
                }
            }
            LoadAcquire { size, t, n } => {
                let [value] = self.load(self.get(n), size);
                self.set(t, value);
            }
            LoadVector {
                t,
                n,
                number,
                whole,
            } => {
                let at = self.get(n).wrapping_add(number as u64);
                self.arm.v[t as usize] = if whole {
                    let [one, two] = self.load(at, 3);
                    u128::from(two) << 64 | u128::from(one)
                } else {
                    let [one] = self.load(at, 3);
                    one.into()
                };
            }
            StoreVector { t, n, number } => {
                let at = self.get(n).wrapping_add(number as u64);
                self.write(at, 3, self.arm.v[t as usize] as u64);
            }
            Atomic { kind, s, t, n } => {
                let (at, by, new) = (self.get(n), self.get(s), self.get(t));
                let there = self.read(at, 3);
                let [value] = self.load(at, 3);
                match kind {
                    0 => self.write(at, 3, there.wrapping_add(by)),
                    1 => self.write(at, 3, by),
                    _ if value == by => self.write(at, 3, new),
                    _ => {}
                }
                self.set(if kind == 2 { s } else { t }, value);
            }
            Add {
                wide,
                kind,
                d,
                n,
                m,
                shift,
            } => {
                let m = if wide {
                    self.get(m) << shift
                } else {
                    u64::from((self.get(m) as u32) << shift)
                };
                self.add(wide, kind, d, self.get(n), m);
            }
            AddNumber {
                wide,
                kind,
                d,
                n,
                number,
            } => {
                self.add(wide, kind, d, self.get(n), number.into());
            }
            Logic {
                wide,
                kind,
                d,
                n,
                m,
                shift,
            } => {
                let m = if wide {
                    self.get(m) << shift
                } else {
                    u64::from((self.get(m) as u32) << shift)
                };
                let m = if kind & 4 != 0 { !m } else { m };
                let n = self.get(n);
                let value = [n & m, n | m, n ^ m, n & m][kind as usize & 3];
                let value = low(value, if wide { 3 } else { 2 });
                if kind & 3 == 3 {
                    let top = if wide { 63 } else { 31 };
                    self.arm.nzcv = ((value >> top) as u32 & 1) << 3 | u32::from(value == 0) << 2;
                }
                self.set(d, value);
            }
            Mask { d, n, bits } => {
                let mask = bits.map_or(0x1f8, |bits| (1 << bits) - 1);
                self.set(d, self.get(n) & mask);
            }
            Move {
                d,
                number,
                kept: false,
            } => self.set(d, number.into()),
            Move {
                d,
                number,
                kept: true,
            } => {
                let kept = self.get(d) & !(0xffff << 16);
                self.set(d, kept | u64::from(number) << 16);
            }
            Bits { kind, d, n, r, s } => {
                let (from, before) = (self.get(n), self.get(d));
                // A field that goes to the lowest bits, or from there.
                let (field, len, at) = if s >= r {
                    (from >> r, s - r + 1, 0)
                } else {
                    (from, s + 1, 64 - r)
                };
                let mask = if len == 64 { u64::MAX } else { (1 << len) - 1 };
                let field = field & mask;
                let value = match kind {
                    0 => (((field << (64 - len)) as i64) >> (64 - len) << at) as u64,
                    1 => before & !(mask << at) | field << at,
                    _ => field << at,
                };
                self.set(d, value);
            }
            Extract { d, n, m, by } => {
                let both = u128::from(self.get(n)) << 64 | u128::from(self.get(m));
                self.set(d, (both >> by) as u64);
            }
            Multiply { d, n, m, a, minus } => {
                let (product, a) = (self.get(n).wrapping_mul(self.get(m)), self.get(a));
                self.set(
                    d,
                    if minus {
                        a.wrapping_sub(product)
                    } else {
                        a.wrapping_add(product)
                    },
                );
            }
            High { d, n, m } => {
                self.set(
                    d,
                    ((u128::from(self.get(n)) * u128::from(self.get(m))) >> 64) as u64,
                );
            }
            Divide { d, n, m } => {
                self.set(d, self.get(n).checked_div(self.get(m)).unwrap_or(0));
            }
            ShiftBy { d, n, m, right } => {
                let (value, by) = (self.get(n), self.get(m) & 63);
                self.set(d, if right { value >> by } else { value << by });
            }
            One { kind, d, n } => {
                let value = self.get(n);
                let value = match kind {
                    0 => value.reverse_bits(),
                    3 => value.swap_bytes(),
                    _ => value.leading_zeros().into(),
                };
                self.set(d, value);
            }
            Select {
                kind,
                d,
                n,
                m,
                cond,
            } => {
                let m = self.get(m);
                let other = [m, m.wrapping_add(1), !m, m.wrapping_neg()][kind as usize];
                self.set(d, if self.holds(cond) { self.get(n) } else { other });
            }
            Carry {
                minus,
                flags,
                d,
                n,
                m,
            } => {
                let m = if minus { !self.get(m) } else { self.get(m) };
                let carry = self.arm.nzcv & 2 != 0;
                let sum = self.sum(self.get(n), m, carry, true, flags);
                self.set(d, sum);
            }
            CompareIf {
                minus,
                n,
                m,
                is_number,
                cond,
                nzcv,
            } => {
                if self.holds(cond) {
                    let m = if is_number { m.into() } else { self.get(m) };
                    self.sum(self.get(n), if minus { !m } else { m }, minus, true, true);
                } else {
                    self.arm.nzcv = nzcv;
                }
            }
            ReadFlags { t } => self.set(t, u64::from(self.arm.nzcv) << 28),
            WriteFlags { t } => self.arm.nzcv = (self.get(t) >> 28) as u32 & 15,
            ReadThread { t } => self.set(t, self.arm.thread),
            WriteThread { t } => self.arm.thread = self.get(t),
            ToVector { d, n, high } => {
                let value = u128::from(self.get(n));
                let v = &mut self.arm.v[d as usize];
                *v = if high {
                    *v & u128::from(u64::MAX) | value << 64
                } else {
                    value
                };
            }
            FromVector { d, n, high } => {
                self.set(
                    d,
                    (self.arm.v[n as usize] >> if high { 64 } else { 0 }) as u64,
                );
            }
            Vectors { d, n, m, copy } => {
                let [n, m] = [n, m].map(|register| self.arm.v[register as usize]);
                let half = |by: u32| ((n >> by) as u64).wrapping_add((m >> by) as u64);
                let sum = u128::from(half(64)) << 64 | u128::from(half(0));
                self.arm.v[d as usize] = if copy { n } else { sum };
            }
            ToStack { n } => self.arm.stack = self.get(n),
            FromStack { d } => self.set(d, self.arm.stack),
            LoadLane { t, n, high } => {
                let [value] = self.load(self.get(n), 3);
                let (v, by) = (&mut self.arm.v[t as usize], u32::from(high) * 64);
                *v = *v & !(u128::from(u64::MAX) << by) | u128::from(value) << by;
            }
            ReadStatus { t } => self.set(t, self.arm.status.into()),
            CompareDoubles { n, m } => {
                let is_signalling =
                    |bits: u64| f64::from_bits(bits).is_nan() && bits >> 51 & 1 == 0;
                let both = [n, m].map(|v| self.arm.v[v as usize] as u64);
                self.arm.status |= u32::from(both.into_iter().any(is_signalling));
                let [n, m] =
                    [n, m].map(|register| f64::from_bits(self.arm.v[register as usize] as u64));
                self.arm.nzcv = match n.partial_cmp(&m) {
                    None => 3,
                    Some(core::cmp::Ordering::Less) => 8,
                    Some(core::cmp::Ordering::Equal) => 6,
                    Some(core::cmp::Ordering::Greater) => 2,
                };
            }
            Nothing(_) => {}
            Go { by } => to = self.arm.pc + i64::from(by),
            // Where it is run is in no value that is compared.
            Call => self.set(30, 0),
            GoIf { cond, by } => {
                if self.holds(cond) {
                    to = self.arm.pc + i64::from(by);
                }
            }
            GoZero { wide, not, t, by } => {
                if (low(self.get(t), if wide { 3 } else { 2 }) == 0) != not {
                    to = self.arm.pc + i64::from(by);
                }
            }
            GoBit { set, t, bit, by } => {
                if (self.get(t) >> bit & 1 != 0) == set {
                    to = self.arm.pc + i64::from(by);
                }
            }
        }
        self.way = (self.way ^ self.arm.pc as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.arm.pc = to;
    }

    fn begin(&mut self, at: u64, size: u32) {
        self.arm.open = Some((at, size, self.began));
        self.is_over_pair = false;
        self.began += 1;
    }

    fn add(&mut self, wide: bool, kind: u32, d: u32, n: u64, m: u64) {
        let minus = kind & 2 != 0;
        let m = if minus { !m } else { m };
        let sum = self.sum(n, m, minus, wide, kind & 1 != 0);
        self.set_as(d, sum, wide);
    }

    /// Until a pair is through, or to the end.
    fn go(mut self, pair: Option<usize>) -> (Arm, Seen) {
        /// Loops here have fewer turns than that, but for some that another value made longer.
        const MOST: usize = 600;
        for _ in 0..MOST {
            if self.arm.pc as usize == self.ops.len() {
                self.seen.ended = true;
                break;
            }
            let is_through =
                |pair| self.began > pair && self.arm.open.is_none_or(|(.., began)| began != pair);
            if pair.is_some_and(is_through) {
                break;
            }
            if let Some(change) = self.change
                && change.before == self.steps
            {
                self.arm.memory[change.word] = change.value;
            }
            self.seen.at_loads.push(self.seen.loads.len());
            self.step();
            self.steps += 1;
        }
        self.seen.ends = self.ends;
        (self.arm, self.seen)
    }
}

/// What is another one at a store if a load in between reads something else.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Depends {
    No,
    /// The CPU or the memory holds something else, and the instructions are the same.
    ByValue,
    /// Something is, by other instructions.
    ByWay,
}

/// How a program comes to its end if another CPU changes something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// As if the CPUs took turns.
    Ordinary,
    /// A pair went by the value, and what had been loaded by way of it was old, but nothing of that was left.
    Forgotten,
    /// The same, but by what is there now the program would not have come to the store: docs/differences.md has this among the differences.
    Guard,
}

/// Which half of a pair reads something else, and by which bits.
fn others() -> impl Iterator<Item = (u32, u64)> {
    const BITS: [u64; 9] = [
        u64::MAX,
        1,
        2,
        4,
        8,
        0x100,
        1 << 31,
        1 << 63,
        0x5a5a_a5a5_c3c3_3c3c,
    ];
    let halves = [0, 1].into_iter();
    halves.flat_map(|half| BITS.map(|bits| (half, bits)))
}

/// A program, and what it begins with.
struct Program {
    ops: Vec<Op>,
    arm: Arm,
}

impl Program {
    fn run(&self, base: u64, other: Option<Other>, pair: Option<usize>) -> (Arm, Seen) {
        self.run_with(base, other, None).go(pair)
    }

    fn run_with<'a>(
        &'a self,
        base: u64,
        other: Option<Other>,
        change: Option<Change<'a>>,
    ) -> Run<'a> {
        Run {
            change,
            steps: 0,
            ends: 0,
            is_over_pair: false,
            arm: self.arm.clone(),
            base,
            ops: &self.ops,
            other,
            began: 0,
            way: 0,
            seen: Seen::default(),
        }
    }

    /// What the program may come to if another CPU does that before some step. ARM's store then fails, or what hangs on the load-exclusive's
    /// value sees all of the change as one before that. `None` if it may come out of its memory.
    fn ends(
        &self,
        base: u64,
        seen: &Seen,
        (word, value): (usize, u64),
        refused: usize,
    ) -> Option<Vec<(Arm, Kind)>> {
        let its = |load: &Load| {
            (load.at.wrapping_sub(base) / 8..=(load.at.wrapping_sub(base) + 15) / 8)
                .contains(&(word as u64))
        };
        let mut old: Vec<(usize, usize)> = Vec::new();
        for stored in &seen.stored {
            let loads = self.by_way(base, seen, stored);
            let loads = loads.into_iter().filter(|&load| its(&seen.loads[load]));
            old.extend(loads.map(|load| (load, stored.began)));
        }
        let mut ends = Vec::new();
        for before in 0..=seen.at_loads.len() {
            let sooner = seen.at_loads.get(before).copied();
            let sooner = sooner.unwrap_or(seen.loads.len());
            let (at, next) = self.until(base, before);
            // Those of the pair that is open there.
            let open = at.open.map(|(.., began)| began);
            let newer: Vec<usize> = (old.iter())
                .filter(|&&(load, began)| load < sooner && Some(began) == open)
                .map(|&(load, _)| load)
                .collect();
            let run = |newer: &[usize], fails| {
                let change = Change {
                    before,
                    word,
                    value,
                    newer,
                    fails,
                };
                let (mut end, its) = self.run_with(base, None, Some(change)).go(None);
                if before == seen.at_loads.len() {
                    end.memory[word] = value;
                }
                let stores = its.stored.iter().any(|stored| Some(stored.began) == open);
                ((its.stays() && its.ended).then_some(its.ends), end, stores)
            };
            // As the CPU here has it: what was loaded is old.
            let (count, plain, stores) = run(&[], None);
            let count = count?;
            if refused == 0 && (newer.is_empty() || !stores) {
                // Without a store what is old may stay.
                ends.push((plain, Kind::Ordinary));
            } else if refused == 0 {
                let (_, end, stores) = run(&newer, None);
                ends.push((end, Kind::Forgotten));
                if !stores {
                    ends.push((plain, Kind::Guard));
                }
            }
            for fails in (next..count).filter(|_| refused != 0) {
                // It has to come to its end there too, with what it has loaded.
                let (count, end, _) = run(&[], Some(fails));
                count?;
                let is_first = fails == next || newer.is_empty();
                let end = if is_first {
                    end
                } else {
                    run(&newer, Some(fails)).1
                };
                ends.push((end, Kind::Ordinary));
            }
        }
        Some(ends)
    }

    /// The CPU before that step, and how many store-exclusives there were.
    fn until(&self, base: u64, step: usize) -> (Arm, usize) {
        let mut run = self.run_with(base, None, None);
        while run.steps < step && (run.arm.pc as usize) < self.ops.len() {
            run.step();
            run.steps += 1;
        }
        (run.arm, run.ends)
    }

    /// Which loads between this pair were by way of the value that its load-exclusive read. Only what registers, flags and memory carry
    /// counts, and not that a branch on the value chose the load.
    fn by_way(&self, base: u64, seen: &Seen, stored: &Stored) -> Vec<usize> {
        let mut found = vec![false; seen.loads.len()];
        let mut left = vec![Which::Exclusive(stored.began)];
        while let Some(which) = left.pop() {
            for (half, bits) in others() {
                let (_, other) = self.run(base, Some((which, half, bits)), Some(stored.began));
                for (at, (load, its)) in seen.loads.iter().zip(&other.loads).enumerate() {
                    let is_between = load.open == Some(stored.began) && !found[at];
                    if is_between && load.way == its.way && load.at != its.at {
                        found[at] = true;
                        left.push(Which::Plain(at));
                    }
                }
            }
        }
        (0..found.len()).filter(|&at| found[at]).collect()
    }

    /// Which of the stores are another one if a load by way of the value reads something else.
    fn depends(&self, base: u64, seen: &Seen) -> Vec<Depends> {
        use Depends::*;
        let depends = |stored: &Stored| {
            let mut depends = No;
            for load in self.by_way(base, seen, stored) {
                for (half, bits) in others() {
                    let other = Some((Which::Plain(load), half, bits));
                    let (_, other) = self.run(base, other, Some(stored.began));
                    let its = other.stored.iter().find(|its| its.began == stored.began);
                    match its {
                        Some(its) if its.way == stored.way && its != stored => return ByValue,
                        Some(its) if its != stored => depends = ByWay,
                        _ => {}
                    }
                }
            }
            depends
        };
        seen.stored.iter().map(depends).collect()
    }
}

/// X0 and X1 are where pairs are, X2 and X3 point to other memory, and X15 counts turns. All others up to X14 are anything.
const FREE: u32 = 15;
const TURNS: u32 = 15;

struct Maker {
    random: Random,
    ops: Vec<Op>,
    /// Registers that were written last.
    fresh: Vec<u32>,
    /// Vector registers that were written.
    vectors: Vec<u32>,
    /// What the last load-exclusive has read.
    old: Vec<u32>,
    /// Nothing comes that makes each pair around it a strict one, and little that mostly does.
    mild: bool,
}

impl Maker {
    fn to(&mut self) -> u32 {
        let d = 4 + self.random.below(FREE - 4);
        self.fresh.push(d);
        d
    }

    fn from(&mut self) -> u32 {
        let some = self.fresh.len().min(3);
        if some > 0 && !self.random.one_in(4) {
            return self.fresh[self.fresh.len() - 1 - self.random.below(some as u32) as usize];
        }
        4 + self.random.below(FREE - 4)
    }

    fn put(&mut self, op: Op) {
        use Op::*;
        if let LoadLane { t: v, .. }
        | LoadVector { t: v, .. }
        | ToVector { d: v, .. }
        | Vectors { d: v, .. } = op
        {
            self.vectors.push(v);
        }
        self.ops.push(match op {
            Atomic { .. } | Call if self.mild => return,
            Pair { load: false, .. } | StoreVector { .. } | Store { .. }
                if self.mild && self.random.one_in(2) =>
            {
                return;
            }
            // Mostly nothing that was loaded in between.
            Store {
                size,
                n,
                by,
                number,
                ..
            } if self.mild && !self.random.one_in(4) => {
                let t = self.random.of(&[0, 1, 2, TURNS, self.old[0]]);
                Store {
                    size,
                    t,
                    n,
                    by,
                    number,
                }
            }
            op => op,
        });
    }

    /// Most of what was written since then gets something that hangs on nothing but X0 and X1, or some part of it does.
    fn clean(&mut self, general: usize, vectors: usize) {
        let mut written = self.fresh[general..].to_vec();
        written.sort_unstable();
        written.dedup();
        for d in written {
            let six = self.random.below(64);
            let op = match self.random.below(24) {
                0 => continue,
                1 => Op::Move {
                    d,
                    number: 9,
                    kept: true,
                },
                2 => Op::Bits {
                    kind: 1,
                    d,
                    n: 0,
                    r: six,
                    s: self.random.below(64),
                },
                3 => Op::Select {
                    kind: six & 3,
                    d,
                    n: 0,
                    m: 1,
                    cond: six % 14,
                },
                4 => Op::Carry {
                    minus: true,
                    flags: false,
                    d,
                    n: 0,
                    m: 1,
                },
                5 => Op::ReadThread { t: d },
                6 => Op::AddNumber {
                    wide: false,
                    kind: 0,
                    d,
                    n: d,
                    number: 0,
                },
                7 => Op::Extract {
                    d,
                    n: 0,
                    m: d,
                    by: six,
                },
                8 => Op::FromVector {
                    d,
                    n: six & 3,
                    high: six & 4 != 0,
                },
                9..=13 => Op::Add {
                    wide: true,
                    kind: six & 3,
                    d,
                    n: 0,
                    m: 1,
                    shift: 0,
                },
                14..=16 => Op::Logic {
                    wide: false,
                    kind: six & 7,
                    d,
                    n: 0,
                    m: 1,
                    shift: 0,
                },
                _ => Op::Move {
                    d,
                    number: six,
                    kept: false,
                },
            };
            self.put(op);
            self.fresh.push(d);
        }
        let mut written = self.vectors[vectors..].to_vec();
        written.sort_unstable();
        written.dedup();
        for d in written {
            match self.random.below(8) {
                0 => {}
                1 => self.put(Op::ToVector {
                    d,
                    n: 0,
                    high: true,
                }),
                _ => self.put(Op::ToVector {
                    d,
                    n: 0,
                    high: false,
                }),
            }
        }
        let cond = self.random.below(14);
        match self.random.below(16) {
            0 => {}
            1 => self.put(Op::CompareIf {
                minus: true,
                n: 0,
                m: 1,
                is_number: false,
                cond,
                nzcv: cond,
            }),
            2 => self.put(Op::Carry {
                minus: true,
                flags: true,
                d: 31,
                n: 0,
                m: 1,
            }),
            3 | 4 => self.put(Op::Logic {
                wide: true,
                kind: 3,
                d: 31,
                n: 0,
                m: 1,
                shift: 0,
            }),
            5 | 6 => self.put(Op::WriteFlags { t: 0 }),
            _ => self.put(Op::AddNumber {
                wide: true,
                kind: 3,
                d: 31,
                n: 0,
                number: cond,
            }),
        }
    }

    /// A load by an address that hangs on what the load-exclusive read, which may have been to memory and back, or through what else holds
    /// a value, and perhaps one more by what that gives.
    fn load_by_way(&mut self) {
        let mut from = self.random.of(&self.old.clone());
        let slot = 8 * self.random.below(8) as i32;
        let base = 2 + self.random.below(2);
        for _ in 0..1 + self.random.below(2) {
            match self.random.below(10) {
                0..=2 => {
                    let (size, by) = (self.random.of(&[3, 3, 2, 1, 0]), By::Offset);
                    self.ops.push(Op::Store {
                        size,
                        t: from,
                        n: base,
                        by,
                        number: slot,
                    });
                    if self.random.one_in(2) {
                        self.reckon();
                    }
                    from = self.to();
                    self.put(Op::Load {
                        size,
                        opc: 1,
                        t: from,
                        n: base,
                        by,
                        number: slot,
                    });
                }
                3 => {
                    self.put(Op::WriteThread { t: from });
                    from = self.to();
                    self.put(Op::ReadThread { t: from });
                }
                4 => {
                    self.put(Op::WriteFlags { t: from });
                    from = self.to();
                    self.put(Op::ReadFlags { t: from });
                }
                5 => {
                    let (d, high) = (self.random.below(4), self.random.one_in(2));
                    self.put(Op::ToVector { d, n: from, high });
                    from = self.to();
                    self.put(Op::FromVector {
                        d: from,
                        n: d,
                        high,
                    });
                }
                8 => {
                    self.put(Op::ToStack { n: from });
                    from = self.to();
                    self.put(Op::FromStack { d: from });
                }
                7 => {
                    let d = self.random.below(4);
                    self.put(Op::ToVector {
                        d,
                        n: from,
                        high: false,
                    });
                    self.put(Op::CompareDoubles { n: d, m: d });
                    let t = self.to();
                    self.put(Op::ReadStatus { t });
                    from = self.to();
                    self.put(Op::Logic {
                        wide: true,
                        kind: 1,
                        d: from,
                        n: 31,
                        m: t,
                        shift: 3,
                    });
                }
                6 => {
                    let (n, cond) = (from, self.random.below(14));
                    self.put(Op::AddNumber {
                        wide: true,
                        kind: 3,
                        d: 31,
                        n,
                        number: cond,
                    });
                    from = self.to();
                    self.put(Op::Select {
                        kind: cond & 3,
                        d: from,
                        n: 2,
                        m: 3,
                        cond,
                    });
                }
                _ => {}
            }
            let t = if self.random.one_in(6) {
                // An address first, of which only the low bits are the value's.
                let (index, to) = (self.to(), self.to());
                self.put(Op::Mask {
                    d: index,
                    n: from,
                    bits: None,
                });
                self.put(Op::Add {
                    wide: true,
                    kind: 0,
                    d: to,
                    n: 2,
                    m: index,
                    shift: 0,
                });
                let (v, high) = (self.random.below(4), self.random.one_in(2));
                self.put(Op::LoadLane { t: v, n: to, high });
                let t = self.to();
                let high = high != self.random.one_in(4);
                self.put(Op::FromVector { d: t, n: v, high });
                t
            } else if self.random.one_in(3) {
                let t = self.to();
                self.put(Op::Load {
                    size: 3,
                    opc: 1,
                    t,
                    n: from,
                    by: By::Offset,
                    number: 0,
                });
                t
            } else {
                let index = self.to();
                self.put(Op::Mask {
                    d: index,
                    n: from,
                    bits: None,
                });
                let t = self.to();
                self.put(Op::Load {
                    size: 3,
                    opc: 1,
                    t,
                    n: 2,
                    by: By::Register,
                    number: index as i32,
                });
                t
            };
            from = t;
        }
    }

    /// Some load, from where it may.
    fn load(&mut self) {
        if !self.old.is_empty() && self.random.one_in(3) {
            return self.load_by_way();
        }
        let random = &mut self.random;
        let n = 2 + random.below(2);
        let number = 8 * random.below(8) as i32;
        match random.below(12) {
            0..=2 => {
                let t = self.to();
                self.put(Op::Load {
                    size: 3,
                    opc: 1,
                    t,
                    n,
                    by: By::Offset,
                    number,
                });
            }
            3 => {
                let (size, opc) = random.of(&[(0, 1), (1, 1), (2, 1), (0, 2), (1, 2), (2, 2)]);
                let by = random.of(&[By::Offset, By::Unscaled]);
                let t = self.to();
                self.put(Op::Load {
                    size,
                    opc,
                    t,
                    n,
                    by,
                    number,
                });
            }
            4 => {
                let by = random.of(&[By::Pre, By::Post]);
                let number = random.of(&[-8, 8, 16]);
                let t = self.to();
                self.put(Op::Load {
                    size: 3,
                    opc: 1,
                    t,
                    n,
                    by,
                    number,
                });
            }
            5 | 6 => {
                let wide = !random.one_in(3);
                let by = random.of(&[By::Offset, By::Offset, By::Post, By::Pre]);
                let t = self.to();
                let u = self.to();
                if t != u {
                    self.put(Op::Pair {
                        wide,
                        load: true,
                        t,
                        u,
                        n,
                        by,
                        number,
                    });
                }
            }
            7 => {
                let (size, t) = (random.of(&[0, 1, 2, 3]), self.to());
                self.put(Op::LoadAcquire { size, t, n });
            }
            8 => {
                let (t, whole, lane) = (random.below(4), random.one_in(2), random.one_in(3));
                self.put(if lane {
                    Op::LoadLane { t, n, high: whole }
                } else {
                    Op::LoadVector {
                        t,
                        n,
                        number: number & !8,
                        whole,
                    }
                });
            }
            // What was loaded says where to load.
            9 | 10 => {
                let from = self.from();
                let index = self.to();
                self.put(Op::Mask {
                    d: index,
                    n: from,
                    bits: None,
                });
                let t = self.to();
                self.put(Op::Load {
                    size: 3,
                    opc: 1,
                    t,
                    n: 2,
                    by: By::Register,
                    number: index as i32,
                });
            }
            _ => {
                let n = self.from();
                let t = self.to();
                self.put(Op::Load {
                    size: 3,
                    opc: 1,
                    t,
                    n,
                    by: By::Offset,
                    number,
                });
            }
        }
    }

    fn reckon(&mut self) {
        let wide = !self.random.one_in(4);
        let (n, m) = (self.from(), self.from());
        let cond = self.random.below(14);
        let kind = self.random.below(4);
        let shift = self.random.of(&[0, 0, 0, 1, 3, 24]);
        let six = self.random.below(64);
        let d = self.to();
        let op = match self.random.below(24) {
            0 | 1 => Op::Add {
                wide,
                kind,
                d,
                n,
                m,
                shift,
            },
            2 | 3 => {
                let number = self.random.of(&[0, 1, 8, 255]);
                // A difference by itself, without a result.
                let is_test = kind & 1 != 0 && self.random.one_in(2);
                Op::AddNumber {
                    wide,
                    kind,
                    d: if is_test { 31 } else { d },
                    n,
                    number,
                }
            }
            4 | 5 => Op::Logic {
                wide,
                kind: self.random.below(8),
                d,
                n,
                m,
                shift,
            },
            6 => Op::Mask {
                d,
                n,
                bits: Some(1 + self.random.below(62)),
            },
            7 => Op::Move {
                d,
                number: self.random.below(1 << 16),
                kept: false,
            },
            8 => Op::Move {
                d,
                number: self.random.below(1 << 16),
                kept: true,
            },
            9 | 10 => Op::Bits {
                kind: kind.min(2),
                d,
                n,
                r: six,
                s: self.random.below(64),
            },
            11 => Op::Extract { d, n, m, by: six },
            12 => {
                let (a, minus) = (self.from(), self.random.one_in(2));
                Op::Multiply { d, n, m, a, minus }
            }
            13 => Op::High { d, n, m },
            14 => Op::Divide { d, n, m },
            15 => Op::ShiftBy {
                d,
                n,
                m,
                right: self.random.one_in(2),
            },
            16 => Op::One {
                kind: self.random.of(&[0, 3, 4]),
                d,
                n,
            },
            17..=19 => Op::Select {
                kind,
                d,
                n,
                m,
                cond,
            },
            20 | 21 => Op::Carry {
                minus: kind & 2 != 0,
                flags: kind & 1 != 0,
                d,
                n,
                m,
            },
            _ => {
                let is_number = self.random.one_in(2);
                let m = if is_number { self.random.below(32) } else { m };
                Op::CompareIf {
                    minus: kind & 1 != 0,
                    n,
                    m,
                    is_number,
                    cond,
                    nzcv: self.random.below(16),
                }
            }
        };
        self.put(op);
    }

    fn odd(&mut self) {
        let random = &mut self.random;
        let [a, b, c] = [0; 3].map(|_| random.below(4));
        let high = random.one_in(2);
        let n = 2 + random.below(2);
        let number = 8 * random.below(8) as i32;
        match random.below(17) {
            0 => {
                let t = self.to();
                self.put(Op::ReadFlags { t });
            }
            1 => {
                let t = self.from();
                self.put(Op::WriteFlags { t });
            }
            2 => {
                let t = self.to();
                self.put(Op::ReadThread { t });
            }
            3 => {
                let t = self.from();
                self.put(Op::WriteThread { t });
            }
            4 => {
                let n = self.from();
                self.put(Op::ToVector { d: a, n, high });
            }
            5 | 6 => {
                let d = self.to();
                self.put(Op::FromVector { d, n: a, high });
            }
            7 | 8 => self.put(Op::Vectors {
                d: a,
                n: b,
                m: c,
                copy: high,
            }),
            9 => self.put(Op::CompareDoubles { n: a, m: b }),
            10 => {
                let t = self.from();
                self.put(Op::Store {
                    size: 3,
                    t,
                    n,
                    by: By::Offset,
                    number,
                });
            }
            11 => {
                let (t, u) = (self.from(), self.from());
                self.put(Op::Pair {
                    wide: true,
                    load: false,
                    t,
                    u,
                    n,
                    by: By::Offset,
                    number,
                });
            }
            12 => self.put(Op::StoreVector { t: a, n, number }),
            13 => {
                let (kind, s) = (self.random.below(3), self.from());
                let t = self.to();
                if kind == 2 {
                    self.fresh.push(s);
                }
                self.put(Op::Atomic { kind, s, t, n });
            }
            14 => {
                let word = self
                    .random
                    .of(&[0xd503_201f, 0xd503_3bbf, 0xd503_39bf, 0xf980_0040]);
                self.put(Op::Nothing(word));
            }
            15 => self.put(Op::Call),
            _ => {
                let t = self.from();
                self.put(Op::Store {
                    size: 2,
                    t,
                    n,
                    by: By::Offset,
                    number,
                });
            }
        }
    }

    /// Something of what a program does, some of it around other parts.
    fn part(&mut self, depth: u32) {
        match self.random.below(20) {
            0..=6 => self.load(),
            7..=12 => self.reckon(),
            13..=15 => self.odd(),
            16..=18 if depth < 3 => {
                let at = self.ops.len();
                self.put(Op::Nothing(0));
                self.parts(1, 3, depth + 1);
                // Another side, or none.
                let over = self.random.one_in(2).then(|| {
                    let over = self.ops.len();
                    self.put(Op::Nothing(0));
                    self.parts(1, 2, depth + 1);
                    over
                });
                let by = |from: usize, to: usize| (to - from) as i32;
                let side = over.map_or(self.ops.len(), |over| over + 1);
                if let Some(over) = over {
                    self.ops[over] = Op::Go {
                        by: by(over, self.ops.len()),
                    };
                }
                let (cond, t) = (self.random.below(14), self.from());
                let (wide, not, bit) = (
                    self.random.one_in(2),
                    self.random.one_in(2),
                    self.random.of(&[0, 1, 2, 3, 8, 31, 63]),
                );
                let by = by(at, side);
                self.ops[at] = match self.random.below(3) {
                    0 => Op::GoIf { cond, by },
                    1 => Op::GoZero { wide, not, t, by },
                    _ => Op::GoBit {
                        set: not,
                        t,
                        bit,
                        by,
                    },
                };
            }
            19 if depth < 2 => {
                let turns = 1 + self.random.below(3);
                self.put(Op::Move {
                    d: TURNS,
                    number: turns,
                    kept: false,
                });
                let head = self.ops.len();
                self.parts(1, 4, 3);
                if self.random.one_in(3) {
                    // What was loaded may end it.
                    let t = self.from();
                    self.put(Op::GoZero {
                        wide: true,
                        not: self.random.0 & 1 != 0,
                        t,
                        by: 3,
                    });
                }
                self.put(Op::AddNumber {
                    wide: true,
                    kind: 3,
                    d: TURNS,
                    n: TURNS,
                    number: 1,
                });
                let by = head as i32 - self.ops.len() as i32;
                self.put(Op::GoIf { cond: 1, by });
            }
            _ => self.reckon(),
        }
    }

    fn parts(&mut self, least: u32, more: u32, depth: u32) {
        for _ in 0..least + self.random.below(more) {
            self.part(depth);
        }
    }

    fn begin(&mut self, two: bool, size: u32, n: u32) {
        let first = self.random.one_in(3);
        let t = self.to();
        self.old = vec![t];
        if two {
            let u = 4 + (t - 4 + 1) % (FREE - 4);
            self.old.push(u);
            self.fresh.push(u);
            self.put(Op::LoadTwo { size, t, u, n });
        } else {
            self.put(Op::LoadExclusive { size, t, n, first });
        }
    }

    fn end(&mut self, two: bool, size: u32, n: u32) {
        let (t, u) = (self.from(), self.from());
        let s = (4..FREE).find(|s| ![t, u].contains(s)).unwrap_or(14);
        self.fresh.push(s);
        self.put(if two {
            Op::StoreTwo { size, s, t, u, n }
        } else {
            Op::StoreExclusive { size, s, t, n }
        });
    }

    fn pair(&mut self) {
        let two = self.random.one_in(5);
        let size = if two {
            2 + self.random.below(2)
        } else {
            self.random.of(&[3, 3, 3, 2, 2, 1, 0])
        };
        let n = self.random.below(2);
        let begins = self.ops.len();
        self.mild = !self.random.one_in(3);
        let since = (self.fresh.len(), self.vectors.len());
        self.begin(two, size, n);
        self.parts(1, 7, 0);
        // What was loaded may say that there is no store.
        let guard = self.random.one_in(4).then(|| {
            if self.random.one_in(2) {
                self.load_by_way();
            }
            let (at, t, cond) = (self.ops.len(), self.from(), self.random.below(14));
            let (kind, wide, not) = (
                self.random.below(3),
                self.random.one_in(2),
                self.random.one_in(2),
            );
            self.put(Op::Nothing(0));
            let over = move |by| match kind {
                0 => Op::GoIf { cond, by },
                1 => Op::GoZero { wide, not, t, by },
                _ => Op::GoBit {
                    set: not,
                    t,
                    bit: cond,
                    by,
                },
            };
            (at, over)
        });
        if self.mild {
            self.clean(since.0, since.1);
        }
        match self.random.below(8) {
            // Begun anew, there or elsewhere, and then the first goes on.
            0 => {
                let n = self.random.below(2);
                self.begin(two, size, n);
                self.parts(0, 4, 1);
            }
            1 => {
                self.end(two, size, 1 - n);
                self.parts(0, 3, 1);
            }
            2 if self.random.one_in(4) => self.put(Op::Clear),
            _ => {}
        }
        if self.random.one_in(4) {
            // Two stores, one on each side.
            let at = self.ops.len();
            self.put(Op::Nothing(0));
            self.parts(0, 2, 2);
            self.end(two, size, n);
            let over = self.ops.len();
            self.put(Op::Nothing(0));
            self.parts(0, 2, 2);
            self.end(two, size, n);
            let (t, cond) = (self.from(), self.random.below(14));
            let by = (over + 1 - at) as i32;
            self.ops[at] = if self.random.one_in(2) {
                Op::GoIf { cond, by }
            } else {
                Op::GoZero {
                    wide: true,
                    not: true,
                    t,
                    by,
                }
            };
            self.ops[over] = Op::Go {
                by: (self.ops.len() - over) as i32,
            };
        } else if self.random.one_in(8) {
            // By another register, which may be of the memory.
            let from = self.from();
            let to = self.to();
            self.put(Op::Logic {
                wide: true,
                kind: 2,
                d: to,
                n: from,
                m: from,
                shift: 0,
            });
            self.put(Op::Add {
                wide: true,
                kind: 0,
                d: to,
                n,
                m: to,
                shift: 0,
            });
            self.end(two, size, to);
            if let Some(Op::StoreExclusive { s, t, n, .. } | Op::StoreTwo { s, t, n, .. }) =
                self.ops.last()
                && (s == n || s == t)
            {
                self.ops.pop();
            }
        } else {
            self.end(two, size, n);
        }
        if let Some((at, over)) = guard {
            self.ops[at] = over((self.ops.len() - at) as i32);
        }
        if self.random.one_in(3)
            && let Some(&s) = self.fresh.last()
        {
            // It never fails here.
            let by = begins as i32 - self.ops.len() as i32;
            self.put(Op::GoZero {
                wide: false,
                not: true,
                t: s,
                by,
            });
        }
    }
}

fn program(number: u64, base: u64) -> Program {
    let mut maker = Maker {
        random: Random::new(number),
        ops: Vec::new(),
        fresh: Vec::new(),
        vectors: Vec::new(),
        old: Vec::new(),
        mild: false,
    };
    maker.parts(0, 3, 1);
    for _ in 0..1 + maker.random.below(3) / 2 {
        maker.pair();
        maker.parts(0, 3, 1);
    }
    let Maker {
        mut random, ops, ..
    } = maker;
    let mut value = |_: usize| match random.below(6) {
        0..=2 => base + 128 + 8 * u64::from(random.below(24)),
        3 => random.below(4).into(),
        _ => random.next(),
    };
    let mut x: [u64; 32] = core::array::from_fn(&mut value);
    let mut memory: [u64; WORDS] = core::array::from_fn(&mut value);
    let v = core::array::from_fn(|n| u128::from(value(n)) << 64 | u128::from(value(n)));
    for word in [0, 2] {
        if random.one_in(4) {
            // One bit more, and it is a signalling NaN.
            memory[word] = f64::INFINITY.to_bits();
        }
    }
    (x[0], x[1], x[2], x[3], x[31]) = (base, base + 16, base + 128, base + 256, 0);
    let arm = Arm {
        x,
        v,
        nzcv: random.below(16),
        status: 0,
        stack: random.next(),
        thread: random.next(),
        pc: 0,
        open: None,
        memory,
        other: BTreeMap::new(),
    };
    Program { ops, arm }
}

#[test]
fn a_program_that_stores_to_the_address_of_its_open_pair_is_not_taken() {
    let base = 1 << 20;
    let its = |ops: &[Op]| {
        let ops = ops.to_vec();
        let arm = program(0, base).arm;
        Program { ops, arm }.run(base, None, None).1.stays()
    };
    let begin = Op::LoadExclusive {
        size: 3,
        t: 4,
        n: 0,
        first: true,
    };
    let end = Op::StoreExclusive {
        size: 3,
        s: 6,
        t: 5,
        n: 0,
    };
    let store = |size, number| Op::Store {
        size,
        t: 5,
        n: 0,
        by: By::Offset,
        number,
    };
    assert!(its(&[begin, end]));
    assert!(its(&[store(3, 0), begin, store(3, 8), end, store(3, 0)]));
    assert!(!its(&[begin, store(3, 0), end]));
    assert!(!its(&[begin, store(0, 7), end]));
}

/// Programs that stay in their memory, one behind the other in a page, each with its number and its place there. The last word is behind all.
fn page(first: u64, base: u64) -> (Vec<u32>, Vec<(u64, usize, Program)>) {
    const PAGE: usize = 4096;
    let (mut words, mut programs) = (Vec::new(), Vec::new());
    for number in first.. {
        let program = program(number, base);
        if words.len() + program.ops.len() + 2 > PAGE {
            break;
        }
        let (_, seen) = program.run(base, None, None);
        if !seen.stays() || !seen.ended {
            continue;
        }
        let at = words.len();
        words.extend(program.ops.iter().map(|op| op.word()));
        // To the end, once that is known.
        words.push(0);
        programs.push((number, at, program));
    }
    let end = words.len();
    for (_, at, program) in &programs {
        let last = at + program.ops.len();
        words[last] = Op::Go {
            by: (end - last) as i32,
        }
        .word();
    }
    (words, programs)
}

fn number(name: &str) -> Option<u64> {
    env::var(name).ok()?.parse().ok()
}

#[test]
fn no_store_goes_by_the_value_where_something_is_left_of_a_load_in_between() {
    /// More than a page has.
    const EACH: u64 = 1 << 12;
    const PAGES: u64 = 40;
    /// Tried each time as well. Programs 4268953657 and 4234006650 lie there: loops that do the same store twice, of which only the later one
    /// has something left of a load.
    const KNOWN: [u64; 2] = [1_042_225, 1_033_693];
    let memory = apart();
    let base = memory.0[0].as_ptr() as u64;
    let first = number("DEPENDS_FIRST").unwrap_or(0);
    let (mut stores, mut depend, mut strict, mut wrong, mut free) = (0, 0, 0, 0, 0);
    let (mut tried, mut words_of_all) = (0, 0);
    let pages = first..first + number("DEPENDS").unwrap_or(PAGES);
    for page_number in KNOWN.into_iter().chain(pages) {
        let (words, programs) = page(page_number * EACH, base);
        let mut machine = Machine::new(words);
        machine.memory = base..base + BYTES;
        if page_number % 2 == 1 {
            machine.plan = Plan::new(features());
        }
        let mut random = Random::new(!page_number);
        tried += programs.len();
        words_of_all += machine.end() - CODE_AT;
        for (number, at, program) in &programs {
            let (end, seen) = program.run(base, None, None);
            let depends = program.depends(base, &seen);
            // As it goes, and with an interrupt somewhere.
            for interrupt in [None, Some(u64::from(random.below(60)))] {
                machine.meanwhile = if random.one_in(2) {
                    Meanwhile::Nothing
                } else {
                    Meanwhile::Drops
                };
                for (to, from) in memory.0.iter().zip(&program.arm.memory) {
                    to.store(*from, SeqCst);
                }
                machine.exchanged.lock().unwrap().clear();
                let mut vcpu = starting_at(*at);
                set(&mut vcpu.cpu, &program.arm);
                let running = Running(*number, program, interrupt, (0, 0));
                machine.run(0, &mut vcpu, interrupt, &|_| ());
                drop(running);
                let exchanged = machine.exchanged.lock().unwrap().clone();
                let mut slow = exchanged.iter().peekable();
                let place = |stored: &Stored| CODE_AT + 4 * (*at as u64 + stored.held.pc as u64);
                let exact: Vec<bool> = (seen.stored.iter())
                    .map(|stored| {
                        let place = (place(stored), stored.at, stored.value);
                        slow.next_if(|its| {
                            // X30 says where the code is, and flags that nobody reads need not be there.
                            its.place == place && its.x[..30] == stored.held.x[..30]
                        })
                        .is_some()
                    })
                    .collect();
                let say = |what: &str| {
                    let stored = seen
                        .stored
                        .iter()
                        .map(|its| (its.held.pc, its.at, its.value));
                    let stored: Vec<_> = stored.collect();
                    println!(
                        "program {number} ({what}), interrupt {interrupt:?}, stores {:x?}, depend {depends:?}, by hand {exchanged:x?}",
                        stored
                    );
                    for op in &program.ops {
                        println!("  {:08x} {op:?}", op.word());
                    }
                };
                stores += exact.len();
                let has_load = |stored: &Stored| {
                    let mut loads = seen.loads.iter();
                    loads.any(|load| load.open == Some(stored.began))
                };
                let by_value = seen.stored.iter().zip(&exact).filter(|(_, exact)| !**exact);
                free += by_value.filter(|(stored, _)| has_load(stored)).count();
                depend += depends
                    .iter()
                    .filter(|&&depends| depends != Depends::No)
                    .count();
                strict += exact.iter().filter(|&&exact| exact).count();
                for (depends, _) in depends.iter().zip(&exact).filter(|(_, exact)| !**exact) {
                    if *depends != Depends::No {
                        say("a store by the value alone, though something is left of a load");
                        wrong += 1;
                    }
                }
                let is_same = same(&vcpu.cpu, &end);
                let there = memory.0.iter().map(|word| word.load(SeqCst));
                if !is_same || !there.eq(end.memory) {
                    say("another end");
                    println!("  is {:x?}\n  not {:x?}", vcpu.cpu.x, end.x);
                    wrong += 1;
                }
                if wrong >= 6 {
                    panic!("enough, at {tried} programs");
                }
            }
        }
    }
    println!(
        "{tried} programs of {} words, {stores} stores, {depend} depend on what was loaded in between, {strict} done the strict way, {free} by the value with a load in between",
        words_of_all / 4
    );
    assert_eq!(wrong, 0);
    assert!(
        depend * 8 > stores && free * 10 > stores,
        "no such programs"
    );
}

/// Another CPU takes the word of a pair away and puts it back, and stores something else into what the program has loaded by way of it.
/// Then the store-exclusive fails, or the end is one that the program comes to if all of that was before its load-exclusive.
#[test]
fn a_store_goes_by_a_value_that_came_back_only_if_that_makes_no_difference() {
    const EACH: u64 = 1 << 12;
    const PAGES: u64 = 10;
    const TIMES: u32 = 6;
    let memory = apart();
    let base = memory.0[0].as_ptr() as u64;
    let first = number("DEPENDS_FIRST").unwrap_or(0);
    let (mut tried, mut refused, mut free, mut guards, mut wrong) = (0, 0, 0, 0, 0);
    for page_number in first..first + number("DEPENDS").unwrap_or(PAGES) {
        let (words, programs) = page(page_number * EACH, base);
        let mut machine = Machine::new(words);
        machine.memory = base..base + BYTES;
        if page_number % 2 == 1 {
            machine.plan = Plan::new(features());
        }
        machine.meanwhile = Meanwhile::Changes;
        let mut random = Random::new(page_number << 32 | 1);
        for (number, at, program) in &programs {
            let (end, seen) = program.run(base, None, None);
            let by_way =
                (seen.stored.iter()).flat_map(|stored| program.by_way(base, &seen, stored));
            let by_way: Vec<usize> = by_way.collect();
            if by_way.is_empty() {
                continue;
            }
            // The first four words are the pairs'.
            let load = seen.loads[random.of(&by_way)];
            let word = (load.at.wrapping_sub(base) / 8) as usize;
            if !(4..WORDS).contains(&word) {
                continue;
            }
            let value = match program.arm.memory[word].wrapping_sub(base) {
                0..BYTES => base + 128 + 8 * u64::from(random.below(24)),
                _ => random.next(),
            };
            machine.change = (base + 8 * word as u64, value);
            // Also where a store fails it has to stay in its memory.
            let ends = |refused| program.ends(base, &seen, (word, value), refused);
            let Some((by_value, failing)) = ends(0).zip(ends(1)) else {
                continue;
            };
            for _ in 0..TIMES {
                for (to, from) in memory.0.iter().zip(&program.arm.memory) {
                    to.store(*from, SeqCst);
                }
                machine.refused.store(0, SeqCst);
                let mut vcpu = starting_at(*at);
                set(&mut vcpu.cpu, &program.arm);
                let when = random.below(12 * program.ops.len() as u32 + 40);
                let running = Running(*number, program, Some(when.into()), machine.change);
                machine.run(0, &mut vcpu, Some(when.into()), &|_| ());
                drop(running);
                let there: [u64; WORDS] = std::array::from_fn(|at| memory.0[at].load(SeqCst));
                let is_it = |(end, _): &&(Arm, Kind)| same(&vcpu.cpu, end) && there == end.memory;
                tried += 1;
                if machine.refused.load(SeqCst) == 0 {
                    // Or it was over before.
                    let is_over = there == end.memory && same(&vcpu.cpu, &end);
                    let found = by_value.iter().find(is_it);
                    free += usize::from(found.is_some_and(|(_, kind)| *kind == Kind::Forgotten));
                    guards += usize::from(found.is_some_and(|(_, kind)| *kind == Kind::Guard));
                    if found.is_some() || is_over {
                        continue;
                    }
                } else {
                    refused += 1;
                    if failing.iter().any(|end| is_it(&end)) {
                        continue;
                    }
                }
                println!(
                    "program {number}, {when} instructions of the host, word {word} is {value:#x}, refused {}",
                    machine.refused.load(SeqCst)
                );
                for op in &program.ops {
                    println!("  {:08x} {op:?}", op.word());
                }
                println!(
                    "  began {:x?}\n  is {:x?} {:x?}",
                    program.arm, vcpu.cpu.x, there
                );
                wrong += 1;
                assert!(wrong < 6, "enough, at {tried} runs");
            }
        }
    }
    println!(
        "{tried} runs, {refused} with a store that failed, {free} by the value with something old behind it that is gone, {guards} behind a guard that was old"
    );
    assert_eq!(wrong, 0);
}

fn set(cpu: &mut Cpu, arm: &Arm) {
    cpu.x[..31].copy_from_slice(&arm.x[..31]);
    for (to, from) in cpu.v.iter_mut().zip(&arm.v) {
        *to = [*from as u64, (*from >> 64) as u64];
    }
    cpu.flags = Flags::from_arm(arm.nzcv << 28);
    cpu.tpidr_el0 = arm.thread;
    cpu.sp = arm.stack;
}

fn saved(cpu: &Cpu) -> u32 {
    to_arm(FlagsAt::Saved, cpu.flags, 0)
}

/// But for X30, which says where the code is.
fn same(cpu: &Cpu, arm: &Arm) -> bool {
    let mut of = Cpu::RESET;
    set(&mut of, arm);
    let general = (0..30).all(|n| cpu.x[n] == of.x[n]);
    let vectors = (0..4).all(|n| cpu.v[n] == of.v[n]);
    let flags = saved(cpu) == saved(&of);
    general
        && vectors
        && flags
        && cpu.sp == of.sp
        && cpu.tpidr_el0 == of.tpidr_el0
        && cpu.pc >= CODE_AT
}
