//! Several vCPUs on the same memory, and one that is interrupted at every host instruction.
//!
//! X0 points to memory, and X1 is how many rounds each vCPU does. A program that finds something wrong
//! ends before X1 is 0. The order of memory is `litmus`'s.
#![cfg(target_arch = "x86_64")]

mod several;

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::thread;

use state::{Cpu, Features, Plan, Vcpu, to_arm};
use unit::FlagsAt;

use several::{CODE_AT, Machine, Meanwhile, VCPUS, starting_at};

/// Adds one, in several sizes: twice at X0, then two bytes at X0 + 16, then 8 bytes at X0 + 24.
const ADD: &[u32] = &[
    0x5280_0022, // mov w2, #1
    0xf822_0003, // ldadd x2, x3, [x0]
    0xb8e2_0004, // ldaddal w2, w4, [x0]
    0x9100_4009, // add x9, x0, #16
    0x7822_0125, // ldaddh w2, w5, [x9]
    0x9100_6009, // add x9, x0, #24
    0xf822_013f, // stadd x2, [x9]
    0xf100_0421, // subs x1, x1, #1
    0x54ff_ff01, // b.ne -8
];

/// Counts at X0 + 64 with a plain load and store, under a lock at X0 of SWPA and STLR.
const LOCK: &[u32] = &[
    0x5280_0022, // mov w2, #1
    0xb8a2_8003, // swpa w2, w3, [x0]
    0x35ff_ffe3, // cbnz w3, -1
    0xf940_2004, // ldr x4, [x0, #64]
    0x9100_0484, // add x4, x4, #1
    0xf900_2004, // str x4, [x0, #64]
    0x889f_fc1f, // stlr wzr, [x0]
    0xf100_0421, // subs x1, x1, #1
    0x54ff_ff01, // b.ne -8
];

/// The same with CASA and LDCLRL, which must find the lock held.
const LOCK_CAS: &[u32] = &[
    0x2a1f_03e3, // mov w3, wzr
    0x5280_0022, // mov w2, #1
    0x88e3_7c02, // casa w3, w2, [x0]
    0x35ff_ffa3, // cbnz w3, -3
    0xf940_2004, // ldr x4, [x0, #64]
    0x9100_0484, // add x4, x4, #1
    0xf900_2004, // str x4, [x0, #64]
    0xb862_1005, // ldclrl w2, w5, [x0]
    0x3400_0065, // cbz w5, +3
    0xf100_0421, // subs x1, x1, #1
    0x54ff_fec1, // b.ne -10
];

/// Takes a node off a stack and puts it back. X0 points to the first node's address, and a count that
/// changes with every step. A node has the next one's address, and a word that says somebody has it.
const STACK: &[u32] = &[
    0xa940_0c02, // ldp x2, x3, [x0]
    0xb4ff_ffe2, // cbz x2, -1
    0xaa02_03e6, // mov x6, x2
    0xaa03_03e7, // mov x7, x3
    0xf940_0044, // ldr x4, [x2]
    0x9100_0465, // add x5, x3, #1
    0x4862_fc04, // caspal x2, x3, x4, x5, [x0]
    0xeb06_005f, // cmp x2, x6
    0xfa47_0060, // ccmp x3, x7, #0, eq
    0x54ff_ff01, // b.ne -8
    0x5280_0028, // mov w8, #1
    0x9100_204b, // add x11, x2, #8
    0xf828_0169, // ldadd x8, x9, [x11]
    0xb500_0229, // cbnz x9, +17
    0xcb08_03e9, // neg x9, x8
    0xf829_0169, // ldadd x9, x9, [x11]
    0xaa02_03ea, // mov x10, x2
    0xa940_0c02, // ldp x2, x3, [x0]
    0xaa02_03e6, // mov x6, x2
    0xaa03_03e7, // mov x7, x3
    0xf900_0142, // str x2, [x10]
    0xaa0a_03e4, // mov x4, x10
    0x9100_0465, // add x5, x3, #1
    0x4862_fc04, // caspal x2, x3, x4, x5, [x0]
    0xeb06_005f, // cmp x2, x6
    0xfa47_0060, // ccmp x3, x7, #0, eq
    0x54ff_ff01, // b.ne -8
    0xf100_0421, // subs x1, x1, #1
    0x54ff_fc81, // b.ne -28
    0xaa1f_03e1, // mov x1, xzr
];

/// Stores a pair of equal numbers, X9 and up, and loads it: its halves may never differ, as long as it is
/// at a multiple of 16.
const PAIR_AT_16: &[u32] = &[
    0xa941_0c02, // ldp x2, x3, [x0, #16]
    0xeb03_005f, // cmp x2, x3
    0x5400_0141, // b.ne +10
    0x6d41_0400, // ldp d0, d1, [x0, #16]
    0x9e66_0004, // fmov x4, d0
    0x9e66_0025, // fmov x5, d1
    0xeb05_009f, // cmp x4, x5
    0x5400_00a1, // b.ne +5
    0x8b09_0028, // add x8, x1, x9
    0xa901_2008, // stp x8, x8, [x0, #16]
    0xf100_0421, // subs x1, x1, #1
    0x54ff_fea1, // b.ne -11
];

/// The same at another offset.
const PAIR_AT_8: &[u32] = &[
    0xa940_8c02, // ldp x2, x3, [x0, #8]
    0xeb03_005f, // cmp x2, x3
    0x5400_0141, // b.ne +10
    0x6d40_8400, // ldp d0, d1, [x0, #8]
    0x9e66_0004, // fmov x4, d0
    0x9e66_0025, // fmov x5, d1
    0xeb05_009f, // cmp x4, x5
    0x5400_00a1, // b.ne +5
    0x8b09_0028, // add x8, x1, x9
    0xa900_a008, // stp x8, x8, [x0, #8]
    0xf100_0421, // subs x1, x1, #1
    0x54ff_fea1, // b.ne -11
];

/// The same where each half goes on into an address, so that it is loaded by itself as well.
const PAIR_FOR_ADDRESSES_AT_16: &[u32] = &[
    0xa941_0c02, // ldp x2, x3, [x0, #16]
    0x927d_0846, // and x6, x2, #0x38
    0x927d_0867, // and x7, x3, #0x38
    0xf866_6806, // ldr x6, [x0, x6]
    0xf867_6807, // ldr x7, [x0, x7]
    0xeb03_005f, // cmp x2, x3
    0x5400_00a1, // b.ne +5
    0x8b09_0028, // add x8, x1, x9
    0xa901_2008, // stp x8, x8, [x0, #16]
    0xf100_0421, // subs x1, x1, #1
    0x54ff_fec1, // b.ne -10
];

/// The same at another offset.
const PAIR_FOR_ADDRESSES_AT_8: &[u32] = &[
    0xa940_8c02, // ldp x2, x3, [x0, #8]
    0x927d_0846, // and x6, x2, #0x38
    0x927d_0867, // and x7, x3, #0x38
    0xf866_6806, // ldr x6, [x0, x6]
    0xf867_6807, // ldr x7, [x0, x7]
    0xeb03_005f, // cmp x2, x3
    0x5400_00a1, // b.ne +5
    0x8b09_0028, // add x8, x1, x9
    0xa900_a008, // stp x8, x8, [x0, #8]
    0xf100_0421, // subs x1, x1, #1
    0x54ff_fec1, // b.ne -10
];

/// The same with X10 for the base, which the program makes of a constant if `base` is one, and with a store of one half behind the load, as
/// where memory is given out. Nobody comes to it, as X12 is 0.
fn half_stored_soon(base: Option<u64>, off: u32, half: u32) -> &'static [u32] {
    let mut words = base.map_or_else(|| vec![0xaa00_03ea], |base| constant(10, base).to_vec()); // mov x10, x0
    words.extend([
        0xa940_0d42 | (off / 8) << 15,        // ldp x2, x3, [x10, #off]
        0xeb03_005f,                          // cmp x2, x3
        0x5400_00e1,                          // b.ne +7
        0xb400_004c,                          // cbz x12, +2
        0xf900_0142 | (off / 8 + half) << 10, // str x2, [x10, #off + 8 * half]
        0x8b09_0028,                          // add x8, x1, x9
        0xa900_2148 | (off / 8) << 15,        // stp x8, x8, [x10, #off]
        0xf100_0421,                          // subs x1, x1, #1
    ]);
    words.push(0x5400_0001 | (words.len() as u32).wrapping_neg() << 13 >> 8); // b.ne to the first
    words.leak()
}

/// MOVZ and three MOVK: the register = this.
fn constant(register: u32, value: u64) -> [u32; 4] {
    std::array::from_fn(|at| {
        let part = (value >> (16 * at)) as u32 & 0xffff;
        let op = if at == 0 { 0xd280_0000 } else { 0xf280_0000 };
        op | (at as u32) << 21 | part << 5 | register
    })
}

/// Sets and clears the bit in X2, which no other vCPU touches, and flips it twice. The greatest and the
/// least X1 go to X0 + 8 and X0 + 16.
const BITS: &[u32] = &[
    0xf822_3004, // ldset x2, x4, [x0]
    0xea02_009f, // tst x4, x2
    0x5400_0181, // b.ne +12
    0xf8e2_1004, // ldclral x2, x4, [x0]
    0xea02_009f, // tst x4, x2
    0x5400_0120, // b.eq +9
    0x3822_2004, // ldeorb w2, w4, [x0]
    0x3822_2004, // ldeorb w2, w4, [x0]
    0x9100_2009, // add x9, x0, #8
    0xf8e1_4124, // ldsmaxal x1, x4, [x9]
    0x9100_4009, // add x9, x0, #16
    0xf861_7124, // lduminl x1, x4, [x9]
    0xf100_0421, // subs x1, x1, #1
    0x54ff_fe61, // b.ne -13
];

/// Each form of an atomic, with addresses in registers of all kinds.
const ALL: &[u32] = &[
    0xf822_0003, // ldadd x2, x3, [x0]
    0x3822_0004, // ldaddb w2, w4, [x0]
    0xf825_001f, // stadd x5, [x0]
    0xf825_101f, // stclr x5, [x0]
    0xb822_301f, // stset w2, [x0]
    0xf825_1013, // ldclr x5, x19, [x0]
    0x7822_2008, // ldeorh w2, w8, [x0]
    0xf822_301f, // stset x2, [x0]
    0xf822_3014, // ldset x2, x20, [x0]
    0x3822_4015, // ldsmaxb w2, w21, [x0]
    0xf825_700a, // ldumin x5, x10, [x0]
    0xf825_8005, // swp x5, x5, [x0]
    0xc8a5_7c02, // cas x5, x2, [x0]
    0xc8a5_7c02, // cas x5, x2, [x0]
    0x48a3_7c02, // cash w3, w2, [x0]
    0xb100_04a6, // adds x6, x5, #1
    0x0824_7c02, // casp w4, w5, w2, w3, [x0]
    0x9a85_04c6, // csinc x6, x6, x5, eq
    0x4824_7c02, // casp x4, x5, x2, x3, [x0]
    0x4824_7ce0, // casp x4, x5, x0, x1, [x7]
    0x4820_7ce4, // casp x0, x1, x4, x5, [x7]
    0xaa0b_03e0, // mov x0, x11
    0xaa0c_03e1, // mov x1, x12
    0x4822_7ce0, // casp x2, x3, x0, x1, [x7]
    0x4822_7c24, // casp x2, x3, x4, x5, [x1]
];

/// A thread takes a node of a list that is its own, by plain accesses, writes it and puts it back. X9 is where the list is, by the register
/// that the kernel has for each thread: the first node's address, and a count of 16 bits.
const LIST_OF_A_THREAD: &[u32] = &[
    0xd53b_d069, // mrs x9, tpidrro_el0
    0xf940_012a, // ldr x10, [x9]
    0xf940_014b, // ldr x11, [x10]
    0xf900_012b, // str x11, [x9]
    0x7940_112c, // ldrh w12, [x9, #8]
    0x5100_058c, // sub w12, w12, #1
    0x7900_112c, // strh w12, [x9, #8]
    0xa900_0d42, // stp x2, x3, [x10]
    0xa940_1544, // ldp x4, x5, [x10]
    0xf940_012b, // ldr x11, [x9]
    0xf800_854b, // str x11, [x10], #8
    0xf81f_855f, // str xzr, [x10], #-8
    0xf900_012a, // str x10, [x9]
    0x7940_112c, // ldrh w12, [x9, #8]
    0x1100_058c, // add w12, w12, #1
    0x7900_112c, // strh w12, [x9, #8]
];

/// The first word of a list is taken and given back as an allocator does it, and what a compare and swap found is asked for at once: one that
/// fails and one that doesn't, of each size. X5 says at the end which ways were taken.
const TAKE_AND_FREE: &[u32] = &[
    0xf940_000c, // ldr x12, [x0]
    0x9100_058c, // add x12, x12, #1
    0xaa0c_03f0, // mov x16, x12
    0xc8b0_7c02, // cas x16, x2, [x0]
    0xeb0c_021f, // cmp x16, x12
    0x5400_0420, // b.eq +33
    0xaa10_03ec, // mov x12, x16
    0xaa0c_03f0, // mov x16, x12
    0xc8b0_7c02, // cas x16, x2, [x0]
    0xeb0c_021f, // cmp x16, x12
    0x5400_0381, // b.ne +28
    0xf900_006c, // str x12, [x3]
    0xf900_0464, // str x4, [x3, #8]
    0xaa02_03ed, // mov x13, x2
    0xc8ad_fc0c, // casl x13, x12, [x0]
    0xeb02_01bf, // cmp x13, x2
    0xaa0d_03e2, // mov x2, x13
    0x54ff_ff81, // b.ne -4
    0x2a0c_03ee, // mov w14, w12
    0x2a0e_03ef, // mov w15, w14
    0x88ef_fc04, // casal w15, w4, [x0]
    0x6b0e_01ff, // cmp w15, w14
    0x5400_0040, // b.eq +2
    0xd280_0025, // mov x5, #1
    0xaa0c_03f0, // mov x16, x12
    0xaa04_03f1, // mov x17, x4
    0xaa02_03e6, // mov x6, x2
    0xaa03_03e7, // mov x7, x3
    0x4870_fd06, // caspal x16, x17, x6, x7, [x8]
    0xeb0c_021f, // cmp x16, x12
    0xfa44_0220, // ccmp x17, x4, #0, eq
    0x5400_00e0, // b.eq +7
    0x9100_08a5, // add x5, x5, #2
    0x2a02_03e9, // mov w9, w2
    0x08a9_7c03, // casb w9, w3, [x0]
    0x6b22_013f, // cmp w9, w2, uxtb
    0x5400_0040, // b.eq +2
    0x9100_10a5, // add x5, x5, #4
    0x9a9f_17ea, // cset x10, eq
    0x8b0a_00a5, // add x5, x5, x10
    0xd503_201f, // nop
];

/// The same inside 16 aligned bytes but not aligned themselves, with the flags of an instruction before.
const INSIDE_16: &[u32] = &[
    0x9100_1009, // add x9, x0, #4
    0xb100_04a6, // adds x6, x5, #1
    0xf822_0123, // ldadd x2, x3, [x9]
    0xf825_113f, // stclr x5, [x9]
    0xc8a5_7d22, // cas x5, x2, [x9]
    0x9a85_04c6, // csinc x6, x6, x5, eq
    0xc85f_7d22, // ldxr x2, [x9]
    0xc803_7d25, // stxr w3, x5, [x9]
    0xc803_7d25, // stxr w3, x5, [x9]
];

/// Counts with exclusives: 8 bytes at X0, a byte at X0 + 16, and a pair at X0 + 32 whose halves must
/// never differ.
const EXCLUSIVE_COUNTERS: &[u32] = &[
    0xc85f_7c02, // ldxr x2, [x0]
    0x9100_0442, // add x2, x2, #1
    0xc803_7c02, // stxr w3, x2, [x0]
    0x35ff_ffa3, // cbnz w3, -3
    0x9100_4009, // add x9, x0, #16
    0x085f_fd22, // ldaxrb w2, [x9]
    0x1100_0442, // add w2, w2, #1
    0x0803_fd22, // stlxrb w3, w2, [x9]
    0x35ff_ffa3, // cbnz w3, -3
    0x9100_8009, // add x9, x0, #32
    0xc87f_9524, // ldaxp x4, x5, [x9]
    0xeb05_009f, // cmp x4, x5
    0x5400_00e1, // b.ne +7
    0x9100_0484, // add x4, x4, #1
    0x9100_04a5, // add x5, x5, #1
    0xc823_9524, // stlxp w3, x4, x5, [x9]
    0x35ff_ff43, // cbnz w3, -6
    0xf100_0421, // subs x1, x1, #1
    0x54ff_fdc1, // b.ne -18
];

/// Counts up in each round and down in every second, as programs count who uses an object: the count is the upper byte of the word at X0,
/// and what goes over it is counted at X7. In between, a flag is read of what the word points to, and nothing is counted without that.
/// X3 is one in the upper byte, X4 is 1 and X5 is -1.
#[rustfmt::skip]
const COUNTS_OF_USES: &[u32] = &[
    0xc85f_7c10, // 1: ldxr x16,[x0]
    0x927d_b202, // and x2,x16,#0xfffffffffff8
    0xf940_1051, // ldr x17,[x2,#32]
    0x3610_0411, // tbz w17,#2,9f
    0x3600_03f0, // tbz w16,#0,9f
    0xd378_fe11, // lsr x17,x16,#56
    0xf103_fe3f, // cmp x17,#255
    0x5400_00a0, // b.eq 2f
    0x8b03_0211, // add x17,x16,x3
    0xc810_7c11, // stxr w16,x17,[x0]
    0x35ff_fed0, // cbnz w16,1b
    0x1400_0005, // b 3f
    0x9240_de11, // 2: and x17,x16,#0xffffffffffffff
    0xc810_7c11, // stxr w16,x17,[x0]
    0x35ff_fe50, // cbnz w16,1b
    0xf824_00e6, // ldadd x4,x6,[x7]
    0x3600_0161, // 3: tbz w1,#0,5f
    0xc85f_7c10, // 4: ldxr x16,[x0]
    0x927d_b211, // and x17,x16,#0xfffffffffff8
    0xf940_1231, // ldr x17,[x17,#32]
    0x3610_01f1, // tbz w17,#2,9f
    0x3600_01d0, // tbz w16,#0,9f
    0xd378_fe11, // lsr x17,x16,#56
    0xb400_00f1, // cbz x17,6f
    0xcb03_0211, // sub x17,x16,x3
    0xc810_fc11, // stlxr w16,x17,[x0]
    0x35ff_fef0, // cbnz w16,4b
    0xf100_0421, // 5: subs x1,x1,#1
    0x54ff_fc81, // b.ne 1b
    0x1400_0006, // b 9f
    0xb248_1e11, // 6: orr x17,x16,#0xff00000000000000
    0xc810_fc11, // stlxr w16,x17,[x0]
    0x35ff_fe30, // cbnz w16,4b
    0xf825_00e6, // ldadd x5,x6,[x7]
    0x17ff_fff9, // b 5b
    0xd503_3f5f, // 9: clrex
];

/// Each form of an exclusive, with addresses in registers of all kinds; some of the stores must fail.
const EXCLUSIVES: &[u32] = &[
    0xc85f_7ce2, // ldxr x2, [x7]
    0xc803_7ce5, // stxr w3, x5, [x7]
    0xc804_7ce5, // stxr w4, x5, [x7]
    0x085f_7ce2, // ldxrb w2, [x7]
    0x0803_fce5, // stlxrb w3, w5, [x7]
    0xc87f_14e4, // ldxp x4, x5, [x7]
    0xc823_10e1, // stxp w3, x1, x4, [x7]
    0xc87f_a428, // ldaxp x8, x9, [x1]
    0xc82a_8420, // stlxp w10, x0, x1, [x1]
    0x887f_1424, // ldxp w4, w5, [x1]
    0x8823_1025, // stxp w3, w5, w4, [x1]
    0xc85f_7ce2, // ldxr x2, [x7]
    0xc803_7c25, // stxr w3, x5, [x1]
    0xc85f_7ce2, // ldxr x2, [x7]
    0xd503_3f5f, // clrex
    0xc823_14e4, // stxp w3, x4, x5, [x7]
];

/// Memory of the vCPUs, on cache lines of its own. Its address here is the one there.
#[repr(align(128))]
struct Shared([AtomicU64; 64]);

impl Shared {
    fn new() -> Shared {
        Shared(std::array::from_fn(|_| AtomicU64::new(0)))
    }

    fn at(&self, index: usize) -> u64 {
        self.0[index].as_ptr() as u64
    }

    fn get(&self, index: usize) -> u64 {
        self.0[index].load(SeqCst)
    }

    fn all(&self) -> Vec<u64> {
        (0..64).map(|index| self.get(index)).collect()
    }
}

/// Runs a program on this many vCPUs at once. `registers` are X0 and on for each of them.
fn together<const N: usize>(
    words: &'static [u32],
    vcpus: usize,
    registers: impl Fn(u64) -> [u64; N],
) {
    let machine = Machine::new(words);
    thread::scope(|scope| {
        for number in 0..vcpus {
            let (machine, first) = (&machine, registers(number as u64));
            scope.spawn(move || {
                let mut vcpu = starting_at(0);
                vcpu.cpu.x[..N].copy_from_slice(&first);
                machine.run(number, &mut vcpu, None, &|_| ());
                assert_eq!(vcpu.cpu.x[1], 0, "vCPU {number} found something wrong");
            });
        }
    });
}

const ROUNDS: u64 = 50_000;
const TOTAL: u64 = ROUNDS * VCPUS as u64;

#[test]
fn no_addition_is_lost() {
    let memory = Shared::new();
    together(ADD, VCPUS, |_| [memory.at(0), ROUNDS]);
    assert_eq!(memory.all()[..4], [2 * TOTAL, 0, TOTAL % (1 << 16), TOTAL]);
}

#[test]
fn no_addition_with_exclusives_is_lost() {
    let memory = Shared::new();
    together(EXCLUSIVE_COUNTERS, VCPUS, |_| [memory.at(0), ROUNDS]);
    assert_eq!(memory.all()[..6], [TOTAL, 0, TOTAL % 256, 0, TOTAL, TOTAL]);
}

/// So many vCPUs count the uses of one object. Whoever else runs is stopped for each such pair that a unit doesn't do by itself, so none may
/// be done by hand, and nobody may leave the unit on the usual way.
fn count_uses(vcpus: usize) {
    let memory = Shared::new();
    let machine = Machine::new(COUNTS_OF_USES);
    let flags = memory.at(16);
    memory.0[16 + 4].store(1 << 2, SeqCst);
    // Few are left up to where it goes over.
    memory.0[0].store(250 << 56 | flags | 1, SeqCst);
    thread::scope(|scope| {
        for number in 0..vcpus {
            let (machine, memory) = (&machine, &memory);
            scope.spawn(move || {
                let mut vcpu = starting_at(0);
                let x = &mut vcpu.cpu.x;
                (x[0], x[1], x[7]) = (memory.at(0), ROUNDS, memory.at(32));
                (x[3], x[4], x[5]) = (1 << 56, 1, u64::MAX);
                machine.run(number, &mut vcpu, None, &|_| ());
                assert_eq!(vcpu.cpu.x[1], 0, "vCPU {number} found no flag");
            });
        }
    });
    let count = memory.get(32) * 256 + (memory.get(0) >> 56);
    assert_eq!(count, 250 + vcpus as u64 * ROUNDS / 2);
    assert_eq!(memory.get(0) << 8, (flags | 1) << 8);
    assert_eq!(machine.by_hand.load(SeqCst), 0, "stores done by hand");
    let entered = machine.entered.load(SeqCst);
    assert!(entered < 100 * vcpus, "{entered} times into units");
}

#[test]
fn uses_are_counted_without_leaving_the_unit() {
    count_uses(1);
}

#[test]
fn no_use_is_lost_whichever_way_the_count_goes() {
    count_uses(VCPUS);
}

#[test]
fn a_lock_keeps_the_others_out() {
    for words in [LOCK, LOCK_CAS] {
        let memory = Shared::new();
        together(words, VCPUS, |_| [memory.at(0), ROUNDS]);
        assert_eq!((memory.get(0), memory.get(8)), (0, TOTAL));
    }
}

/// The offset or the base, or both, make the address a multiple of 16.
#[test]
fn nobody_sees_half_of_an_aligned_pair() {
    for (words, base) in [
        (PAIR_AT_16, 0),
        (PAIR_AT_8, 1),
        (PAIR_FOR_ADDRESSES_AT_16, 0),
        (PAIR_FOR_ADDRESSES_AT_8, 1),
    ] {
        let memory = Shared::new();
        together(words, VCPUS, |number| {
            let mut registers = [0; 10];
            (registers[0], registers[1]) = (memory.at(base), 100 * ROUNDS);
            registers[9] = number << 32;
            registers
        });
        assert_eq!(memory.get(2), memory.get(3));
    }
}

/// A half that is loaded by itself as well must be the one access's, whoever stores between the two.
#[test]
fn nobody_sees_half_of_an_aligned_pair_whose_half_is_stored_soon() {
    for (index, off) in [(0, 16), (1, 8)] {
        for (half, known) in [(0, false), (1, false), (0, true), (1, true)] {
            let memory = Shared::new();
            let base = known.then(|| memory.at(index));
            together(half_stored_soon(base, off, half), VCPUS, |number| {
                let mut registers = [0; 13];
                (registers[0], registers[1]) = (memory.at(index), 100 * ROUNDS);
                registers[9] = number << 32;
                registers
            });
            assert_eq!(memory.get(2), memory.get(3));
        }
    }
}

#[test]
fn a_node_is_taken_by_one_vcpu_alone() {
    const NODES: usize = 6;
    let memory = Shared::new();
    let node = |index: usize| memory.at(8 * (index + 1));
    for index in 0..NODES {
        let next = if index + 1 < NODES {
            node(index + 1)
        } else {
            0
        };
        memory.0[8 * (index + 1)].store(next, SeqCst);
    }
    memory.0[0].store(node(0), SeqCst);
    together(STACK, VCPUS, |_| [memory.at(0), ROUNDS]);
    assert_eq!(memory.get(1), 2 * TOTAL);
    let mut left: Vec<u64> = (0..NODES).map(node).collect();
    let mut at = memory.get(0);
    while at != 0 {
        let place = left.iter().position(|&node| node == at);
        left.remove(place.unwrap());
        // SAFETY: one of the nodes, by the line above.
        at = unsafe { AtomicU64::from_ptr(at as *mut u64) }.load(SeqCst);
    }
    assert!(left.is_empty(), "lost: {left:x?}");
}

#[test]
fn bits_and_bounds_of_several_vcpus_dont_disturb_each_other() {
    let memory = Shared::new();
    memory.0[2].store(u64::MAX, SeqCst);
    together(BITS, VCPUS, |number| [memory.at(0), ROUNDS, 1 << number]);
    assert_eq!(memory.all()[..3], [0, ROUNDS, 1]);
}

/// What a program without a branch leaves, all of it.
#[derive(Debug, PartialEq)]
struct After {
    x: [u64; 31],
    sp: u64,
    monitor: (Option<u64>, [u64; 2]),
    memory: Vec<u64>,
}

impl After {
    fn new(cpu: &Cpu, memory: &Shared) -> After {
        After {
            x: cpu.x,
            sp: cpu.sp,
            monitor: (cpu.exclusive_address(false), cpu.excl_val),
            memory: memory.all(),
        }
    }
}

/// Runs a program without a branch, and again for each of its host instructions, with an interrupt
/// before that one. Wherever it is taken, the state is the one between two of the program's words.
fn interrupt_everywhere(words: &'static [u32]) {
    interrupt_everywhere_in(&Shared::new(), words);
}

fn interrupt_everywhere_in(memory: &Shared, words: &'static [u32]) {
    let start = || {
        for (index, cell) in (0..).zip(&memory.0) {
            cell.store(0x8182_8384_8586_8788 + index * 0x0101_0101, SeqCst);
        }
        let mut vcpu = starting_at(0);
        vcpu.cpu.x = std::array::from_fn(|at| 0x0123_4567_89ab_cdef * (at as u64 + 1));
        (vcpu.cpu.x[0], vcpu.cpu.x[1]) = (memory.at(0), memory.at(16));
        (vcpu.cpu.x[7], vcpu.cpu.sp) = (memory.at(32), memory.at(48));
        (vcpu.cpu.x[11], vcpu.cpu.x[12]) = (memory.at(0), memory.at(16));
        vcpu.shown.tpidrro_el0 = memory.at(40);
        memory.0[40].store(memory.at(44), SeqCst);
        memory.0[44].store(memory.at(46), SeqCst);
        vcpu
    };
    let expected: Vec<After> = (0..=words.len())
        .map(|count| {
            let mut vcpu = start();
            if count > 0 {
                Machine::new(&words[..count]).run(0, &mut vcpu, None, &|_| ());
            }
            After::new(&vcpu.cpu, memory)
        })
        .collect();
    for plan in [Plan::new, Plan::for_macos, Plan::for_wide] {
        for meanwhile in [Meanwhile::Nothing, Meanwhile::Drops] {
            let mut machine = Machine::new(words);
            (machine.plan, machine.meanwhile) = (plan(Features::default()), meanwhile);
            everywhere(&machine, memory, &start, &expected);
        }
    }
}

fn everywhere(
    machine: &Machine,
    memory: &Shared,
    start: &dyn Fn() -> Box<Vcpu>,
    expected: &[After],
) {
    let words = expected.len() - 1;
    let mut vcpu = start();
    machine.run(0, &mut vcpu, None, &|_| ());
    let nzcv = |cpu: &Cpu| to_arm(FlagsAt::Saved, cpu.flags, 0);
    let flags = nzcv(&vcpu.cpu);
    let mut at = 0;
    loop {
        let mut vcpu = start();
        let check = |cpu: &Cpu| {
            let word = (cpu.pc - CODE_AT) as usize / 4;
            assert_eq!(
                After::new(cpu, memory),
                expected[word],
                "before word {word}, at {at}"
            );
        };
        let interrupted = machine.run(0, &mut vcpu, Some(at), &check);
        assert_eq!(
            Some(&After::new(&vcpu.cpu, memory)),
            expected.last(),
            "at {at}"
        );
        assert_eq!(nzcv(&vcpu.cpu), flags, "at {at}");
        if !interrupted {
            break;
        }
        at += 1;
    }
    assert!(at as usize > words, "it was never interrupted");
}

#[test]
fn an_interrupt_finds_an_atomic_done_or_not_begun() {
    interrupt_everywhere(ALL);
}

#[test]
fn an_interrupt_finds_one_that_is_not_aligned_done_or_not_begun() {
    interrupt_everywhere(INSIDE_16);
}

/// Nothing else guards such a list. And a kernel may put the thread's PC back to where a sequence like this began: only if the PC says
/// exactly what has been done is that right.
#[test]
fn an_interrupt_finds_each_access_of_a_threads_own_list_done_or_not_begun() {
    interrupt_everywhere(LIST_OF_A_THREAD);
}

/// Such a pair has up to three loads, and a fault of any is found at the same place as an interrupt.
#[test]
fn an_interrupt_finds_a_pair_whose_half_is_stored_soon_loaded_or_not_begun() {
    let memory = Shared::new();
    let mut words = Vec::new();
    for index in [32, 33] {
        words.extend(constant(10, memory.at(index)));
        for base in [7, 10] {
            for (at, half) in [(2, 0), (3, 1), (4, 1), (5, 0)] {
                words.extend([
                    0xa940_0c02 | at << 15 | base << 5, // ldp x2, x3, [base, #8 * at]
                    0x9100_0444,                        // add x4, x2, #1
                    0xf900_0004 | (at + half) << 10 | base << 5, // str x4, [base, #8 * (at + half)]
                ]);
            }
        }
    }
    interrupt_everywhere_in(&memory, words.leak());
}

#[test]
fn an_interrupt_finds_an_exclusive_done_or_not_begun() {
    interrupt_everywhere(EXCLUSIVES);
}

/// Whatever another vCPU does to the unit meanwhile, and wherever this one is: the way that is taken behind a compare and swap is that of
/// what it found, and nothing is done twice.
#[test]
fn a_block_is_taken_and_given_back_once_wherever_it_is_interrupted() {
    let memory = Shared::new();
    let start = || {
        for (index, cell) in (0..).zip(&memory.0) {
            cell.store(0x22a_9000_0041_0a00 + index * 0x0101_0101, SeqCst);
        }
        let mut vcpu = starting_at(0);
        vcpu.cpu.x = std::array::from_fn(|at| 0x0123_4567_89ab_cdef * (at as u64 + 1));
        (vcpu.cpu.x[0], vcpu.cpu.x[3]) = (memory.at(0), memory.at(16));
        (vcpu.cpu.x[8], vcpu.cpu.x[5]) = (memory.at(32), 0);
        vcpu
    };
    let states = Mutex::new(Vec::new());
    let mut last = None;
    for plan in [Plan::new, Plan::for_macos, Plan::for_wide] {
        for meanwhile in [Meanwhile::Nothing, Meanwhile::Drops] {
            let mut machine = Machine::new(TAKE_AND_FREE);
            (machine.plan, machine.meanwhile) = (plan(Features::default()), meanwhile);
            let first =
                machine.plan == Plan::new(Features::default()) && meanwhile == Meanwhile::Nothing;
            let mut at = 0;
            loop {
                let mut vcpu = start();
                // Between two words it is always as it was the first time.
                let check = |cpu: &Cpu| {
                    let is = (cpu.pc, After::new(cpu, &memory));
                    let mut states = states.lock().unwrap();
                    if !states.contains(&is) {
                        assert!(first, "{meanwhile:?} at {at}: {is:x?}");
                        states.push(is);
                    }
                };
                let interrupted = machine.run(0, &mut vcpu, Some(at), &check);
                let is = After::new(&vcpu.cpu, &memory);
                assert_eq!(is.x[5], 6, "{meanwhile:?} at {at}");
                let last = last.get_or_insert_with(|| After::new(&vcpu.cpu, &memory));
                assert_eq!(&is, &*last, "{meanwhile:?} at {at}");
                if !interrupted {
                    break;
                }
                at += 1;
            }
            assert!(
                at as usize > TAKE_AND_FREE.len(),
                "it was never interrupted"
            );
        }
    }
    // One to a word, as each is come to once, and none is halfway through one.
    let mut words: Vec<u64> = states
        .into_inner()
        .unwrap()
        .iter()
        .map(|(pc, _)| *pc)
        .collect();
    words.sort_unstable();
    let all = words.len();
    words.dedup();
    assert_eq!(words.len(), all, "a word was found in two states");
}
