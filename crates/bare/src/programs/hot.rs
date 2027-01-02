//! Loops made at random, with calls in them, that run long enough for a machine to make other code of them than it had at first.
//!
//! Each is run from one and the same state again and again, at EL1 or EL0, and has to end in the state that it ended in the first
//! time, in all registers, the flags and the memory. A timer interrupts it anywhere, and takes away one of its pages now
//! and then, which its next access brings back. Then other instructions are in the same places.
//!
//! Two vCPUs do that, each with pages of its own, and now and then both run one program at once, each with its own data. Then the pages
//! of the code are taken away as well, while the other one may be in the middle of them: it must not go on there, which functions show by
//! counting their calls. The other vCPUs have nothing to do: a machine
//! may use them for that other code.
use core::arch::naked_asm;
use core::cell::UnsafeCell;
use core::hint::spin_loop;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use super::{EFFORT, now};
use crate::cpu::{DONE, Frame, SVC, enter, hook, user};
use crate::gic::{self, ENABLE, VIRTUAL, acknowledge, end, mark, set_priority};
use crate::mmu::{Granule, HIGH, MEMORY, NOT_GLOBAL, Tables, USER, climb, fresh, reach, use_low};
use crate::start::number;

const AT_WORK: usize = 2;
/// Programs of each vCPU, and for how many milliseconds each runs.
const PROGRAMS: u64 = 40;
const LONG: u64 = 160;

const PAGE: u64 = 1 << 14;
/// Behind the memory, where the high half has nothing. The vCPUs' code and data are so far apart.
const KERNELS: u64 = HIGH + 0x10_0000_0000;
const USERS: u64 = 0x10_0000_0000;
const APART: u64 = 1 << 20;
/// Two pages of code, and two of data with others beside them that are not there.
const DATA: u64 = 4 * PAGE;
/// The part of the data that a program may change, in the middle of both pages.
const FROM: u64 = PAGE - 0x1800;
const UNTIL: u64 = PAGE + 0x1800;
/// Behind that part, from the middle on: how often functions of each page of code were called.
const CALLS: u64 = 0x1880;
/// EL0's stack is at the end of the data.
const STACK: u64 = 2 * PAGE - 64;

/// Which programs ended otherwise, how many ended at all, and how often one ran.
static OTHER: AtomicU64 = AtomicU64::new(0);
static ENDED: AtomicU64 = AtomicU64::new(0);
static RUNS: AtomicU64 = AtomicU64::new(0);
static READY: AtomicU64 = AtomicU64::new(0);
/// How often a vCPU has come to where [both meet](meet).
static MET: AtomicU64 = AtomicU64::new(0);
/// Whether both run one program, that of the first vCPU; where its code is, and how often a page of it was taken away.
static IS_SHARED: AtomicU64 = AtomicU64::new(0);
static CODE: AtomicU64 = AtomicU64::new(0);
static TAKEN: AtomicU64 = AtomicU64::new(0);
/// Where each vCPU's data is, and how often one was seen to go on in a page that was away.
static DATAS: [AtomicU64; AT_WORK] = [const { AtomicU64::new(0) }; AT_WORK];
static AWAY: AtomicU64 = AtomicU64::new(0);
/// How often one of them has brought back a page of that code.
static BACK: AtomicU64 = AtomicU64::new(0);

/// What a vCPU's handler needs.
#[derive(Clone, Copy)]
struct Own {
    random: Random,
    tables: [Tables; 2],
    data: u64,
    /// Until when a program is seldom interrupted, so that a machine that follows it for a while sees whole turns.
    quiet: u64,
    /// How many of its pages were taken away and came back.
    taken: u64,
}
struct Owns([UnsafeCell<Option<Own>>; AT_WORK]);
// SAFETY: each vCPU reaches only its own, and the handler alone does while interrupts are let in.
unsafe impl Sync for Owns {}
static OWNS: Owns = Owns([const { UnsafeCell::new(None) }; AT_WORK]);

fn own() -> Option<&'static mut Own> {
    // SAFETY: as said at `Owns`.
    unsafe { (*OWNS.0.get(number())?.get()).as_mut() }
}

/// `xorshift64*`.
#[derive(Clone, Copy)]
struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, end: u32) -> u32 {
        (((self.next() >> 32) * u64::from(end)) >> 32) as u32
    }
    fn of<T: Copy>(&mut self, some: &[T]) -> T {
        some[self.below(some.len() as u32) as usize]
    }
}

/// Where the registers of an instruction go: X4 to X15 and X19 to X27 have numbers, X0 and X1 addresses of words, X2 and X3 count,
/// X16 and X17 are for what takes several instructions, and X28 is the middle of the data.
#[derive(Clone, Copy)]
enum Field {
    D,
    N,
    M,
    A,
    Base,
    /// A word near the base.
    Near,
    /// A vector register, by where it goes.
    Vd,
    Vn,
    Vm,
    /// Four bits that say when, or which flags.
    Cond,
    /// Six bits, as for a shift.
    Six,
}

/// Instructions with the bits that stay.
const SOME: &[(u32, &[Field])] = {
    use Field::{A, Base, Cond, D, M, N, Near, Six, Vd, Vm, Vn};
    &[
        (0x9100_0400, &[D, N]),           // add #1
        (0xd100_4000, &[D, N]),           // sub #16
        (0x3100_0c00, &[D, N]),           // adds w, #3
        (0x8b00_0000, &[D, N, M]),        // add
        (0x8b00_0000, &[D, N, M, Six]),   // add, lsl
        (0x0b40_1000, &[D, N, M]),        // add w, lsr #4
        (0x8b20_c000, &[D, N, M]),        // add, sxtw
        (0xcb00_0000, &[D, N, M]),        // sub
        (0xeb00_0000, &[D, N, M]),        // subs
        (0xab00_0000, &[D, N, M]),        // adds
        (0x6b00_001f, &[N, M]),           // cmp w
        (0xeb00_001f, &[N, M]),           // cmp
        (0xf100_401f, &[N]),              // cmp #16
        (0xfa40_0800, &[N, Cond]),        // ccmp #0
        (0x7a40_1000, &[N, M, Cond]),     // ccmp w, ne
        (0x9a80_0000, &[D, N, M, Cond]),  // csel
        (0x9a80_0400, &[D, N, M, Cond]),  // csinc
        (0xda80_0000, &[D, N, M, Cond]),  // csinv
        (0x5a80_0400, &[D, N, M, Cond]),  // csneg w
        (0x8a00_0000, &[D, N, M]),        // and
        (0xaa00_0000, &[D, N, M, Six]),   // orr, lsl
        (0xca00_0000, &[D, N, M]),        // eor
        (0xea00_0000, &[D, N, M]),        // ands
        (0xf240_1c1f, &[N]),              // tst #0xff
        (0x9240_1c00, &[D, N]),           // and #0xff
        (0x9ac0_2000, &[D, N, M]),        // lsl
        (0x9ac0_2400, &[D, N, M]),        // lsr
        (0x1ac0_2800, &[D, N, M]),        // asr w
        (0x9ac0_2c00, &[D, N, M]),        // ror
        (0xd340_fc00, &[D, N]),           // lsr #0
        (0xd348_3c00, &[D, N]),           // ubfx #8, #8
        (0x9340_7c00, &[D, N]),           // sxtw
        (0xb340_3c00, &[D, N]),           // bfxil #0, #16
        (0x93c0_1400, &[D, N, M]),        // extr
        (0x9b00_0000, &[D, N, M, A]),     // madd
        (0x1b00_8000, &[D, N, M, A]),     // msub w
        (0x9ba0_0000, &[D, N, M, A]),     // umaddl
        (0x9bc0_7c00, &[D, N, M]),        // umulh
        (0x9ac0_0800, &[D, N, M]),        // udiv
        (0x1ac0_0c00, &[D, N, M]),        // sdiv w
        (0x9a00_0000, &[D, N, M]),        // adc
        (0xba00_0000, &[D, N, M]),        // adcs
        (0xfa00_0000, &[D, N, M]),        // sbcs
        (0xdac0_0c00, &[D, N]),           // rev
        (0x5ac0_0800, &[D, N]),           // rev w
        (0xdac0_1000, &[D, N]),           // clz
        (0xdac0_0000, &[D, N]),           // rbit
        (0xd53b_4200, &[D]),              // mrs nzcv
        (0xd53b_d060, &[D]),              // mrs tpidrro_el0
        (0xdac1_47e0, &[D]),              // xpacd
        (0xf940_0000, &[D, Base, Near]),  // ldr
        (0xb940_0400, &[D, Base]),        // ldr w, #4
        (0x3940_0c00, &[D, Base]),        // ldrb, #3
        (0x7980_0400, &[D, Base]),        // ldrsh, #2
        (0xf85f_c000, &[D, Base]),        // ldur #-4
        (0xf900_0000, &[D, Base, Near]),  // str
        (0xb900_0800, &[D, Base]),        // str w, #8
        (0x3900_1400, &[D, Base]),        // strb, #5
        (0x7900_0c00, &[D, Base]),        // strh, #6
        (0xf81f_4000, &[D, Base]),        // stur #-12
        (0xa900_0000, &[D, A, Base]),     // stp
        (0xa93f_0000, &[D, A, Base]),     // stp #-16
        (0xf820_1000, &[D, Base, M]),     // ldclr
        (0xb8e0_3000, &[D, Base, M]),     // ldsetal w
        (0xf820_8000, &[D, Base, M]),     // swp
        (0xf8e0_0000, &[D, Base, M]),     // ldaddal
        (0xf8e0_2000, &[D, Base, M]),     // ldeoral
        (0xc8a0_7c00, &[D, Base, M]),     // cas
        (0x88e0_fc00, &[D, Base, M]),     // casal w
        (0xc89f_fc00, &[D, Base]),        // stlr
        (0xc8df_fc00, &[D, Base]),        // ldar
        (0x08df_fc00, &[D, Base]),        // ldarb
        (0xd503_3bbf, &[]),               // dmb ish
        (0xd503_39bf, &[]),               // dmb ishld
        (0xf980_0000, &[Base]),           // prfm
        (0x3dc0_0000, &[Vd, Base]),       // ldr q
        (0x3d80_0000, &[Vd, Base]),       // str q
        (0xfd40_0000, &[Vd, Base, Near]), // ldr d
        (0xfd00_0000, &[Vd, Base, Near]), // str d
        (0x9e66_0000, &[D, Vn]),          // fmov x, d
        (0x9e67_0000, &[Vd, N]),          // fmov d, x
        (0x4e08_0c00, &[Vd, N]),          // dup 2d
        (0x4e18_3c00, &[D, Vn]),          // mov x, v.d[1]
        (0x6e20_8c00, &[Vd, Vn, Vm]),     // cmeq 16b
        (0x4ea0_1c00, &[Vd, Vn, Vm]),     // orr 16b
        (0x6e20_1c00, &[Vd, Vn, Vm]),     // eor 16b
        (0x4ee0_8400, &[Vd, Vn, Vm]),     // add 2d
        (0x4e00_0000, &[Vd, Vn, Vm]),     // tbl
        (0x6e31_a800, &[Vd, Vn]),         // uminv b
    ]
};
/// What takes several, with X16 and X17. Zero ends them.
const TOGETHER: &[[u32; 6]] = &[
    [0xf800_8410, 0xf85f_8c11, 0, 0, 0, 0], // str x16, [x0], #8; ldr x17, [x0, #-8]!
    [0xf840_8411, 0xf81f_8c30, 0, 0, 0, 0], // ldr x17, [x0], #8; str x16, [x1, #-8]!
    [0xa9bf_4030, 0xa8c1_4430, 0, 0, 0, 0], // stp x16, x16, [x1, #-16]!; ldp x16, x17, [x1], #16
    [0x9100_2021, 0xf940_0030, 0xd100_2021, 0, 0, 0], // add x1, x1, #8; ldr x16, [x1]; sub x1, x1, #8
    // ldxr x17, [x0]; add x17, x17, #1; stxr w16, x17, [x0]; cbnz w16
    [0xc85f_7c11, 0x9100_0631, 0xc810_7c11, 0x35ff_ffb0, 0, 0],
    // ldaxp x16, x17, [x28]; add x17, x17, x16; stlxp w5, x17, x16, [x28]; cbnz w5
    [0xc87f_c790, 0x8b10_0231, 0xc825_c391, 0x35ff_ffa5, 0, 0],
    // mov x16, x4; mov x17, x19; casp x16, x17, x6, x7, [x28]
    [0xaa04_03f0, 0xaa13_03f1, 0x4830_7f86, 0, 0, 0],
    // mov x8, x20; mov x9, x21; caspal x8, x9, x10, x11, [x28]
    [0xaa14_03e8, 0xaa15_03e9, 0x4868_ff8a, 0, 0, 0],
    // What a machine may do in registers that are twice as wide.
    [0xce62_8020, 0xce60_8423, 0, 0, 0, 0], // sha512h q0, q1, v2.2d; sha512h2 q3, q1, v0.2d
    [0xcec0_80a4, 0xce66_88a4, 0, 0, 0, 0], // sha512su0 v4.2d, v5.2d; sha512su1 v4.2d, v5.2d, v6.2d
    [0x5e02_4020, 0x5e02_5023, 0, 0, 0, 0], // sha256h q0, q1, v2.4s; sha256h2 q3, q1, v2.4s
    [0x5e28_28a4, 0x5e06_60a4, 0, 0, 0, 0], // sha256su0 v4.4s, v5.4s; sha256su1 v4.4s, v5.4s, v6.4s
    [0x4c40_8380, 0x4c00_8380, 0, 0, 0, 0], // ld2 and st2 of v0 and v1.16b, [x28]
    [0x4c40_0b80, 0x4c00_0b80, 0, 0, 0, 0], // ld4 and st4 of v0 to v3.4s, [x28]
    [0xad40_0420, 0xad01_0420, 0, 0, 0, 0], // ldp q0, q1, [x1]; stp q0, q1, [x1, #32]
    [0x2e62_c020, 0x6e62_c023, 0x4e43_5804, 0, 0, 0], // umull v0.4s, v1.4h, v2.4h; umull2 v3.4s; uzp2 v4.8h
    [0xd538_d090, 0xd518_d084, 0xd538_d091, 0xd518_d090, 0, 0], // of TPIDR_EL1, there and back
    [0xd503_42df, 0x9100_0610, 0xd503_42ff, 0, 0, 0], // msr daifset, #2; add x16, x16, #1; msr daifclr, #2
    [
        0xd53b_4210,
        0xd503_42df,
        0xd538_4251,
        0xd503_42ff,
        0xd51b_4210,
        0,
    ], // mrs nzcv; mask; mrs currentel..; open; msr nzcv
    [0xd503_3fdf, 0, 0, 0, 0, 0],                     // isb
    [0xd503_3b9f, 0, 0, 0, 0, 0],                     // dsb ish
];
/// From here on they are EL1's alone.
const OF_EL1: usize = 16;
/// Those of FEAT_SHA512 and of FEAT_SHA256, which a machine may lack: what it has to say of them at the least, and which.
const HASHES: [(u64, core::ops::Range<usize>); 2] = [(2, 8..10), (1, 10..12)];

const RET: u32 = 0xd65f_03c0;
const CODE_WORDS: usize = 2 * PAGE as usize / 4;

/// A program in the making: its code goes to the first page, and some of its functions to the second.
struct Program<'a> {
    random: &'a mut Random,
    code: *mut u32,
    len: usize,
    /// Its registers with numbers.
    pool: [u32; 8],
    pooled: u32,
    is_user: bool,
    /// How often an address may move.
    moves: u32,
}

impl Program<'_> {
    fn put(&mut self, word: u32) {
        assert!(self.len < CODE_WORDS, "a program is too long");
        // SAFETY: inside the two pages of the code.
        let at = unsafe { self.code.add(self.len) };
        // SAFETY: as above, and the page is there while nobody runs the program.
        unsafe { at.write_volatile(word) };
        self.len += 1;
    }

    /// Has a branch that was put at `at` go to `to`, 19 or 26 bits of it.
    fn lead(&self, at: usize, to: usize, bits: u32) {
        let by = (to as i64 - at as i64) as u32 & ((1 << bits) - 1);
        let by = if bits == 26 { by } else { by << 5 };
        // SAFETY: as above.
        let place = unsafe { self.code.add(at) };
        // SAFETY: as above.
        let word = unsafe { place.read_volatile() };
        // SAFETY: as above.
        unsafe { place.write_volatile(word | by) };
    }

    fn register(&mut self) -> u32 {
        self.pool[self.random.below(self.pooled) as usize]
    }

    fn one(&mut self) {
        let (word, fields) = self.random.of(SOME);
        let mut word = word;
        for field in fields {
            word |= match field {
                Field::D => self.register(),
                Field::N => self.register() << 5,
                Field::M => self.register() << 16,
                Field::A => self.register() << 10,
                Field::Base => self.random.of(&[0, 1, 1, 28]) << 5,
                Field::Near => self.random.below(8) << 10,
                Field::Vd => self.random.below(8),
                Field::Vn => self.random.below(8) << 5,
                Field::Vm => self.random.below(8) << 16,
                Field::Cond => self.random.below(16) << 12,
                Field::Six => self.random.below(64) << 10,
            };
        }
        self.put(word);
    }

    fn body(&mut self, count: u32) {
        for _ in 0..count {
            match self.random.below(16) {
                0 | 1 => {
                    let known = if self.is_user { OF_EL1 } else { TOGETHER.len() };
                    let one = self.random.below(known as u32) as usize;
                    let sha2 = read!("id_aa64isar0_el1") >> 12 & 0xf;
                    let lacks = |(least, of): &(u64, core::ops::Range<usize>)| {
                        sha2 < *least && of.contains(&one)
                    };
                    if HASHES.iter().any(lacks) {
                        continue;
                    }
                    TOGETHER[one]
                        .into_iter()
                        .take_while(|word| *word != 0)
                        .for_each(|word| self.put(word));
                }
                2 | 3 => {
                    // Over a few of them, or not.
                    let on = self.register();
                    let branch = self.random.of(&[0x5400_0000, 0xb400_0000, 0x3500_0000]);
                    let bits = if branch >> 24 == 0x54 {
                        self.random.below(14)
                    } else {
                        on
                    };
                    let at = self.len;
                    self.put(branch | bits);
                    for _ in 0..=self.random.below(3) {
                        self.one();
                    }
                    self.lead(at, self.len, 19);
                }
                4 if self.moves > 0 => {
                    self.moves -= 1;
                    // add or sub x0 or x1, the same, #8
                    let (base, by) = (self.random.below(2), 8);
                    let word = self.random.of(&[0x9100_0000, 0xd100_0000]);
                    self.put(word | by << 10 | base << 5 | base);
                }
                _ => self.one(),
            }
        }
    }

    /// A loop that calls functions, some of which call others.
    fn make(&mut self) {
        const FUNCTIONS: usize = 4;
        let mut calls = [(0, 0, 0); 16];
        let mut called = 0;
        self.put(0xa9bf_7bfd); // stp x29, x30, [sp, #-16]!
        for vector in 0..8 {
            self.put(0x3dc0_0380 | (16 + vector) << 10 | vector); // ldr q, [x28, #256 and on]
        }
        let turns = 8 + self.random.below(56);
        self.put(0xd280_0002 | turns << 5);
        let head = self.len;
        let mut call = |program: &mut Self, first: usize| {
            let to = first + program.random.below((FUNCTIONS - first) as u32) as usize;
            let how = program.random.below(3);
            calls[called] = (program.len, to, if how == 0 { 26 } else { 19 });
            called += 1;
            match how {
                0 => program.put(0x9400_0000), // bl
                1 => {
                    program.put(0x1000_0010); // adr x16, and blr
                    program.put(0xd63f_0200);
                }
                _ => {
                    // By a place in the memory, as methods are found: adr x16; str x16, [x28, #-32]; ldr x17; blr x17
                    [0x1000_0010, 0xf81e_0390, 0xf85e_0391, 0xd63f_0220]
                        .into_iter()
                        .for_each(|word| program.put(word));
                }
            }
        };
        for _ in 0..=self.random.below(3) {
            let some = self.random.below(12);
            self.body(some);
            match self.random.below(4) {
                0 => {
                    // A loop in it.
                    let turns = 1 + self.random.below(3);
                    self.put(0xd280_0003 | turns << 5);
                    let head = self.len;
                    let some = 1 + self.random.below(5);
                    let moves = core::mem::take(&mut self.moves);
                    self.body(some);
                    self.moves = moves;
                    self.put(0xd100_0463);
                    let at = self.len;
                    self.put(0xb500_0003);
                    self.lead(at, head, 19);
                }
                _ => call(self, 0),
            }
        }
        self.put(0xf100_0442); // subs x2, x2, #1
        let at = self.len;
        self.put(0x5400_0001);
        self.lead(at, head, 19);
        // What the vector registers have at the end goes where it is compared.
        for vector in 0..8 {
            self.put(0x3d80_0380 | (16 + vector) << 10 | vector); // str q, [x28, #256 and on]
        }
        self.put(0xa8c1_7bfd); // ldp x29, x30, [sp], #16
        self.put(RET);
        let mut at = [0; FUNCTIONS];
        for (function, at) in at.iter_mut().enumerate() {
            if function == FUNCTIONS / 2 && self.random.below(2) == 0 {
                self.len = CODE_WORDS / 2 + 16 * self.random.below(32) as usize;
            }
            *at = self.len;
            // It counts its calls: ldr x16, [x28, #]; add x16, x16, #1; str; and mov x16, #0, as that is compared.
            let page = self.len / (CODE_WORDS / 2);
            let place = (CALLS / 8) as u32 + page as u32;
            [
                0xf940_0390 | place << 10,
                0x9100_0610,
                0xf900_0390 | place << 10,
                0xd280_0010,
            ]
            .into_iter()
            .for_each(|word| self.put(word));
            let some = self.random.below(10);
            let has_frame = function == 0 || self.random.below(3) == 0;
            if has_frame {
                self.put(0xa9be_7bfd); // stp x29, x30, [sp, #-32]!
                self.put(0x9100_03fd); // mov x29, sp
                let kept = self.register();
                self.put(0xf900_0be0 | kept); // str, [sp, #16]
                self.body(some);
                if function == 0 {
                    call(self, 1);
                }
                self.put(0xf940_0be0 | kept);
                self.put(0xa8c2_7bfd);
            } else {
                self.body(some);
            }
            self.put(RET);
        }
        for (from, to, bits) in calls.into_iter().take(called) {
            self.lead(from, at[to], bits);
        }
    }
}

/// Calls the code at X30 of the frame with its other registers, NZCV from its `spsr`, and leaves in it what they are then.
#[unsafe(naked)]
unsafe extern "C" fn call(frame: *mut Frame) {
    naked_asm!(
        "stp x29, x30, [sp, #-112]!",
        "stp x19, x20, [sp, #16]",
        "stp x21, x22, [sp, #32]",
        "stp x23, x24, [sp, #48]",
        "stp x25, x26, [sp, #64]",
        "stp x27, x28, [sp, #80]",
        "str x0, [sp, #96]",
        "ldr x1, [x0, #{spsr}]",
        "msr nzcv, x1",
        "ldr x30, [x0, #240]",
        "ldp x2, x3, [x0, #16]",
        "ldp x4, x5, [x0, #32]",
        "ldp x6, x7, [x0, #48]",
        "ldp x8, x9, [x0, #64]",
        "ldp x10, x11, [x0, #80]",
        "ldp x12, x13, [x0, #96]",
        "ldp x14, x15, [x0, #112]",
        "ldp x16, x17, [x0, #128]",
        "ldp x18, x19, [x0, #144]",
        "ldp x20, x21, [x0, #160]",
        "ldp x22, x23, [x0, #176]",
        "ldp x24, x25, [x0, #192]",
        "ldp x26, x27, [x0, #208]",
        "ldr x28, [x0, #224]",
        "ldp x0, x1, [x0]",
        "blr x30",
        "ldr x30, [sp, #96]",
        "stp x0, x1, [x30]",
        "stp x2, x3, [x30, #16]",
        "stp x4, x5, [x30, #32]",
        "stp x6, x7, [x30, #48]",
        "stp x8, x9, [x30, #64]",
        "stp x10, x11, [x30, #80]",
        "stp x12, x13, [x30, #96]",
        "stp x14, x15, [x30, #112]",
        "stp x16, x17, [x30, #128]",
        "stp x18, x19, [x30, #144]",
        "stp x20, x21, [x30, #160]",
        "stp x22, x23, [x30, #176]",
        "stp x24, x25, [x30, #192]",
        "stp x26, x27, [x30, #208]",
        "str x28, [x30, #224]",
        "mrs x1, nzcv",
        "str x1, [x30, #{spsr}]",
        "ldp x19, x20, [sp, #16]",
        "ldp x21, x22, [sp, #32]",
        "ldp x23, x24, [sp, #48]",
        "ldp x25, x26, [sp, #64]",
        "ldp x27, x28, [sp, #80]",
        "ldp x29, x30, [sp], #112",
        "ret",
        spsr = const core::mem::offset_of!(Frame, spsr),
    )
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

/// The addresses of a vCPU's code at EL1 and EL0.
fn places(cpu: u64) -> [u64; 2] {
    [KERNELS, USERS].map(|half| half + cpu * APART)
}

const BITS: u64 = MEMORY | NOT_GLOBAL;

extern "C" fn main() {
    let low = Tables::new(Granule::K16);
    let high = Tables {
        granule: Granule::K16,
        root: read!("ttbr1_el1") & 0xffff_ffff_f000,
    };
    use_low(low.root);
    gic::start();
    for cpu in 0..AT_WORK as u64 {
        let [kernels, users] = places(cpu);
        let (code, data) = (fresh(2), fresh(2));
        for page in [0, PAGE] {
            high.map(kernels + page, 3, code + page, MEMORY);
            low.map(users + page, 3, code + page, BITS | USER);
            high.map(kernels + DATA + page, 3, data + page, MEMORY);
            low.map(users + DATA + page, 3, data + page, BITS | USER);
        }
        // SAFETY: that vCPU has not begun.
        let own = unsafe { &mut *OWNS.0[cpu as usize].get() };
        *own = Some(Own {
            random: Random(0x9e37_79b9_7f4a_7c15 * (cpu + 1)),
            tables: [high, low],
            data,
            quiet: 0,
            taken: 0,
        });
    }
    for cpu in 1..bare::RACERS as u64 {
        crate::psci::start(cpu);
    }
    let since = now();
    work();
    while ENDED.load(SeqCst) < all() {
        spin_loop();
    }
    let ms = (now() - since) * 1000 / read!("cntfrq_el0");
    say!(
        "programs that ended otherwise than the first time: {}",
        OTHER.load(SeqCst)
    );
    say!(
        "times that one went on in code that was taken away: {}",
        AWAY.load(SeqCst)
    );
    let taken = own().map_or(0, |own| own.taken);
    say!(
        "# {} programs, run {} times, in {ms} ms, pages of vCPU 0 taken {taken} times, and of code that both ran {}",
        all(),
        RUNS.load(SeqCst),
        TAKEN.load(SeqCst)
    );
}

fn all() -> u64 {
    AT_WORK as u64 * PROGRAMS * EFFORT.load(SeqCst)
}

pub(crate) fn other(number: usize) -> ! {
    if number < AT_WORK {
        let low = own().map(|own| own.tables[1].root);
        use_low(low.unwrap_or_default());
        work();
    }
    // It wakes up now and then, as those of a system do. A machine may look only then whether there is something for it to do.
    gic::join();
    mark(ENABLE, VIRTUAL);
    loop {
        set!("cntv_tval_el0", read!("cntfrq_el0") / 1000);
        set!("cntv_ctl_el0", 1);
        // SAFETY: only waits. No interrupt is let in, and the first vCPU ends all.
        unsafe { core::arch::asm!("wfi") };
    }
}

/// Waits until both vCPUs are here.
fn meet() {
    let mine = MET.fetch_add(1, SeqCst) + 1;
    let all = mine.next_multiple_of(AT_WORK as u64);
    while MET.load(SeqCst) < all {
        spin_loop();
    }
    settle();
}

/// Takes away a page at that place of the vCPU's in both halves.
fn take_away(tables: &[Tables; 2], cpu: u64, page: u64) {
    for (tables, at) in tables.iter().zip(places(cpu)) {
        tables.set(at + page, 3, 0);
        maintain!("tlbi vaae1is", (at + page) >> 12 & ((1 << 44) - 1));
    }
}

/// Whether the other vCPU goes on in that page of the code, which has just been taken away. It may bring it back, and take it away
/// itself once more: such a page says nothing. `back` is `BACK` from before it was taken away.
fn watch(page: u64, back: u64) {
    let Some(other) = DATAS.get(AT_WORK - 1 - number()) else {
        return;
    };
    let place = other.load(SeqCst) + PAGE + CALLS + page / PAGE * 8;
    // SAFETY: inside that vCPU's data, which stays where it is.
    let calls = || unsafe { reach::<u64>(place).read_volatile() };
    let first = calls();
    let until = now() + read!("cntfrq_el0") / 50_000;
    while now() < until {
        spin_loop();
    }
    let more = calls().wrapping_sub(first);
    // Asked behind that: whoever brings it back counts it before he goes on.
    let is_away = BACK.load(SeqCst) == back;
    // What the vCPU had fetched before may still have run.
    if is_away && more > 2 {
        AWAY.fetch_add(1, SeqCst);
    }
}

/// Interrupts of the timer, and the accesses to a page that was taken away.
fn came(frame: &mut Frame) {
    let Some(own) = own() else { return };
    if frame.vector & 0x1ff == 0x80 {
        let interrupt = acknowledge();
        let hz = read!("cntfrq_el0");
        let most = if now() < own.quiet { 30_000 } else { 300 };
        let us = 20 + u64::from(own.random.below(most));
        set!("cntv_tval_el0", hz * us / 1_000_000);
        end(interrupt);
        let page = u64::from(own.random.below(2)) * PAGE;
        match own.random.below(4) {
            0 => {
                take_away(&own.tables, number() as u64, DATA + page);
                own.taken += 1;
            }
            1 if IS_SHARED.load(SeqCst) != 0 => {
                let back = BACK.load(SeqCst);
                take_away(&own.tables, 0, page);
                TAKEN.fetch_add(1, SeqCst);
                watch(page, back);
            }
            _ => {}
        }
        return;
    }
    let page = frame.far & !(PAGE - 1);
    let cpu = number() as u64;
    let is_abort = matches!(frame.class(), 0x24 | 0x25);
    let is_fetch = matches!(frame.class(), 0x20 | 0x21);
    let of_both = places(0);
    for (half, bits) in [MEMORY, BITS | USER].into_iter().enumerate() {
        let tables = &own.tables[half];
        let offset = page.wrapping_sub(places(cpu)[half] + DATA);
        if is_abort && offset < 2 * PAGE {
            tables.map(page, 3, own.data + offset, bits);
            return;
        }
        // The other vCPU may have brought it back already.
        let offset = page.wrapping_sub(of_both[half]);
        if is_fetch && offset < 2 * PAGE {
            tables.map(page, 3, CODE.load(SeqCst) + offset, bits);
            BACK.fetch_add(1, SeqCst);
            return;
        }
    }
    say!(
        "vCPU {cpu}: vector {:x} esr {:08x} at {:x}, address {:x}",
        frame.vector,
        frame.esr,
        frame.elr,
        frame.far
    );
    crate::psci::off()
}

/// Makes a program at that physical address, and it known.
fn make(random: &mut Random, code: u64, is_user: bool) {
    let mut pool = [0; 8];
    let pooled = 3 + random.below(6);
    for place in &mut pool {
        *place = random.of(&[
            4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 19, 20, 21, 22, 23, 24, 25, 26, 27,
        ]);
    }
    let mut program = Program {
        random,
        code: reach(code),
        len: 0,
        pool,
        pooled,
        is_user,
        moves: 2,
    };
    program.make();
    // Where EL0's code comes back to.
    let last = CODE_WORDS as u64 - 1;
    // SAFETY: the last word of the code.
    unsafe { reach::<u32>(code + last * 4).write_volatile(0xd400_0001 | (DONE as u32) << 5) };
    for line in (0..2 * PAGE).step_by(64) {
        // SAFETY: only makes known what was written.
        unsafe { core::arch::asm!("dc cvau, {0}", in(reg) reach::<u8>(code + line)) };
    }
    settle();
    for line in (0..2 * PAGE).step_by(64) {
        // SAFETY: as above.
        unsafe { core::arch::asm!("ic ivau, {0}", in(reg) reach::<u8>(code + line)) };
    }
    settle();
}

/// Makes programs and runs them.
fn work() {
    let cpu = number() as u64;
    set!("cpacr_el1", 3 << 20);
    hook(Some(came));
    gic::join();
    mark(ENABLE, VIRTUAL);
    set_priority(VIRTUAL, 0x40);
    READY.fetch_add(1, SeqCst);
    while READY.load(SeqCst) < AT_WORK as u64 {
        spin_loop();
    }
    let hz = read!("cntfrq_el0");
    let mut random = Random(0xdead_beef + cpu);
    let [kernels, users] = places(cpu);
    let Some(&mut Own {
        tables: [high, _],
        data,
        ..
    }) = own()
    else {
        return;
    };
    // SAFETY: an entry of a table of ours.
    let its_code = unsafe { high.place(kernels, 3).read_volatile() } & 0xffff_ffff_c000;
    if cpu == 0 {
        CODE.store(its_code, SeqCst);
    }
    DATAS[cpu as usize].store(data, SeqCst);
    set!("cntv_tval_el0", hz / 10_000);
    set!("cntv_ctl_el0", 1);
    for number in 0..PROGRAMS * EFFORT.load(SeqCst) {
        let is_user = number % 2 == 1;
        // One at EL1 and one at EL0 out of eight.
        let is_shared = number % 8 >= 6;
        if is_shared {
            // The other one may still be in the last one's code.
            meet();
        }
        let (from, code) = if is_shared {
            (0, CODE.load(SeqCst))
        } else {
            (cpu, its_code)
        };
        let half = usize::from(is_user);
        // Where its code is, and its data.
        let (at, base) = (places(from)[half], [kernels, users][half]);
        // Where EL0's code comes back to.
        let last = CODE_WORDS as u64 - 1;
        if from == cpu {
            make(&mut random, code, is_user);
        }
        if is_shared {
            meet();
            IS_SHARED.store(1, SeqCst);
        }
        let mut state = Frame::default();
        for x in &mut state.x[4..28] {
            let value = random.next();
            *x = match random.below(4) {
                0 => value % 64,
                1 => u64::from(value as u32),
                2 => (value % 5).wrapping_sub(2),
                _ => value,
            };
        }
        let middle = base + DATA + PAGE;
        state.x[28] = middle;
        for x in &mut state.x[..2] {
            *x = middle + 8 * u64::from(random.below(9)) - 32;
        }
        state.spsr = u64::from(random.below(16)) << 28;
        let seed = random.next();
        let mut first = None;
        let until = now() + hz * LONG / 1000;
        if let Some(own) = own() {
            own.quiet = until - hz * LONG / 2000;
        }
        let mut runs = 0;
        while now() < until {
            fill(data, seed);
            let mut frame = state;
            if is_user {
                frame.x[30] = at + last * 4;
                frame.elr = at;
                frame.sp = base + DATA + STACK;
                users_turn(&mut frame);
            } else {
                frame.x[30] = at;
                // SAFETY: the handler keeps all registers.
                unsafe { core::arch::asm!("msr daifclr, #2") };
                // SAFETY: the code changes its own data and stack alone.
                unsafe { call(&mut frame) };
                // SAFETY: as above.
                unsafe { core::arch::asm!("msr daifset, #2") };
            }
            let sum = sum(data, &frame);
            runs += 1;
            if *first.get_or_insert(sum) != sum {
                OTHER.fetch_add(1, SeqCst);
                say!(
                    "vCPU {cpu}: program {number} ended otherwise the {runs}th time: {:x?} flags {:x}",
                    &frame.x[..29],
                    frame.spsr
                );
                break;
            }
        }
        if is_shared {
            meet();
            IS_SHARED.store(0, SeqCst);
        }
        RUNS.fetch_add(runs, SeqCst);
        ENDED.fetch_add(1, SeqCst);
    }
    set!("cntv_ctl_el0", 0);
}

fn settle() {
    crate::mmu::settle();
}

/// Runs a frame at EL0 until it is through.
fn users_turn(frame: &mut Frame) {
    let fresh = user(0, 0, 0);
    frame.spsr |= fresh.spsr & !(0xf << 28);
    loop {
        enter(frame);
        if frame.class() == SVC && frame.vector & 0x1ff != 0x80 {
            frame.spsr &= 0xf << 28;
            return;
        }
        came(frame);
    }
}

/// What a program finds in its memory.
fn fill(data: u64, seed: u64) {
    let mut value = seed;
    for at in (FROM..UNTIL).step_by(8) {
        value = value
            .wrapping_mul(0x5851_f42d_4c95_7f2d)
            .wrapping_add(seed | 1);
        // SAFETY: inside the data.
        unsafe { reach::<u64>(data + at).write_volatile(value) };
    }
}

/// All that a program leaves behind.
fn sum(data: u64, frame: &Frame) -> u64 {
    let mut sum = frame.spsr;
    let mut add = |value: u64| {
        sum = (sum ^ value)
            .wrapping_mul(0x9fb2_1c65_1e98_df25)
            .rotate_left(29)
    };
    frame.x[..29].iter().for_each(|&x| add(x));
    for at in (FROM..UNTIL).step_by(8) {
        // SAFETY: as above.
        add(unsafe { reach::<u64>(data + at).read_volatile() });
    }
    sum
}
