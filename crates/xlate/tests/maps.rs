//! Loops, calls and switches that keep registers elsewhere than the plan does, against the same code translated one
//! instruction at a time, which never does. Each is also interrupted after every host instruction.
#![cfg(target_arch = "x86_64")]

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering};

use a64_tests::case::Case;
use a64_tests::compare::{compare_changed, compare_program};
use a64_tests::places::{What, wrong};
use a64_tests::{CODE_AT, Machine, Outcome, State, WINDOW_AT, WINDOW_BYTES, Window};
use by_hand::Translator;
use run_user::Tester;
use runtime::{Hints, Host, NoPeek, Peek, Reach, Translate, Undone};
use state::{Cpu, Features, Plan, Vcpu};
use unit::{Ctx, Unit};
use xlate::{Request, translate};

/// Translates as [`Translator`], or one instruction at a time where the last word is [`MARK`], which no
/// program reaches, or in units as short as [`MOST`] says.
struct Either {
    translator: Translator,
    plan: Plan,
}

const MARK: u32 = 0xdead;

/// Those of any guest: units keep other registers.
fn plans() -> [Plan; 3] {
    [Plan::new, Plan::for_macos, Plan::for_wide].map(|plan| plan(Features::default()))
}

/// How many units had maps of their own, and not only one to free registers for an instruction.
static MAPPED: AtomicU32 = AtomicU32::new(0);
/// How many tables of switches were read.
static SWITCHES: AtomicU32 = AtomicU32::new(0);
/// How far the window, whose first bytes are the tables, is from the code, in bytes.
const TABLES_AT: i64 = WINDOW_AT as i64 - CODE_AT as i64;

thread_local! {
    /// The tables of the program that runs.
    static TABLES: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// The words that units were asked for at, but for one instruction at a time.
    static ENTRIES: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    /// How many instructions a unit has at most, if that is less than otherwise.
    static MOST: Cell<Option<u32>> = const { Cell::new(None) };
}

impl Translate for Either {
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        ctx: Ctx,
        hints: &Hints<'_>,
        _: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool {
        let marked = words.contains(&MARK).then_some(1);
        if let Some(limit) = marked.or_else(|| MOST.get()) {
            let request = Request {
                words,
                entry,
                ctx,
                tagged: hints.tagged,
                ends: hints.ends,
                splits: &unit::Words::NONE,
                plan: &self.plan,
                limit,
            };
            translate(&request, &mut NoPeek, out);
        } else {
            // Some tables are read wrong.
            let mut peek = |offset: i64, into: &mut [u8]| {
                TABLES.with_borrow(|tables| {
                    for (at, byte) in (offset - TABLES_AT..).zip(into) {
                        let entry = tables.get(at as usize).copied().unwrap_or_default();
                        *byte = if entry % 5 == 3 { entry ^ 4 } else { entry };
                    }
                });
                SWITCHES.fetch_add(1, Ordering::Relaxed);
                offset % 16 != 0
            };
            ENTRIES.with_borrow_mut(|entries| entries.push(entry));
            self.translator
                .translate(words, entry, ctx, hints, &mut peek, out);
            MAPPED.fetch_add(u32::from(out.maps.len() > 1), Ordering::Relaxed);
        }
        assert_eq!(out.check(), Ok(()));
        assert_eq!(wrong(out, words, &self.plan.map), [], "{words:#010x?}");
        true
    }

    fn operate(&mut self, number: u16, cpu: &mut Cpu, word: u32) {
        self.translator.operate(number, cpu, word);
    }

    fn access(
        &mut self,
        number: u16,
        vcpu: &mut Vcpu,
        word: u32,
        host: &mut dyn Host,
    ) -> Result<(), Undone> {
        self.translator.access(number, vcpu, word, host)
    }

    fn reach(&mut self, vcpu: &Vcpu, word: u32) -> Option<Reach> {
        self.translator.reach(vcpu, word)
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, end: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 32) % u64::from(end)) as u32
    }
}

/// X20 and X21 count loops, X22 holds the window's address, and X28 counts the cases of switches that were
/// gone to. The others change at random.
const COUNTERS: [u32; 2] = [20, 21];
const BASE: u32 = 22;

/// The first of a pair that has neither the counters nor the base in it.
fn even(register: u32) -> u32 {
    if register == BASE + 1 {
        BASE + 2
    } else {
        register & !1
    }
}

struct Program {
    words: Vec<u32>,
    /// Calls, whose target comes last.
    calls: Vec<usize>,
    /// The tables of switches, and where the cases are.
    tables: Vec<u8>,
    cases: Vec<u32>,
    random: Random,
}

impl Program {
    fn register(&mut self) -> u32 {
        let any = self.random.below(25);
        if any >= COUNTERS[0] { any + 3 } else { any }
    }

    /// An instruction on vector registers, all 32 of which it may have.
    fn vectors(&mut self) {
        let [d, n, m] = [0; 3].map(|_| self.random.below(32));
        let small = self.random.below(16);
        let x = self.register();
        let [three, two] = [m << 16 | n << 5 | d, n << 5 | d];
        self.words.push(match self.random.below(14) {
            0 => 0x4ea0_8400 | three,                                  // add v.4s
            1 => 0x4ea0_9400 | three, // mla v.4s, which reads what it writes
            2 => 0x6e60_1c00 | three, // bsl
            3 => 0x4e80_3800 | three, // zip1 v.4s
            4 => 0x6e00_0000 | small << 11 | three, // ext
            5 => 0x4e61_2800 | two,   // xtn2 v.8h, which keeps the lower half
            6 => 0x0f10_a400 | two,   // sshll v.4s
            7 => 0x4e08_3c00 | n << 5 | x, // umov x, v.d[0]
            8 => 0x4e08_1c00 | x << 5 | d, // ins v.d[0], x
            9 => 0x3dc0_0000 | small << 10 | BASE << 5 | d, // ldr q
            10 => 0x3d80_0000 | small << 10 | BASE << 5 | d, // str q
            11 => 0xad00_0000 | small << 15 | m << 10 | BASE << 5 | d, // stp q
            12 => 0x1e20_2800 | three, // fadd s, which many of the numbers trap in
            _ => 0x6ea0_1c00 | three, // bit
        });
    }

    /// A loop of one stretch, longer than two parts with vector registers in other places need.
    fn long(seed: u64) -> Program {
        let mut this = Program::empty(seed);
        this.words.push(0xd280_0000 | 2 << 5 | COUNTERS[0]);
        let start = this.words.len() as i32;
        for _ in 0..100 + this.random.below(100) {
            if this.random.below(6) == 0 {
                this.plain();
            } else {
                this.vectors();
            }
        }
        this.words
            .push(0xd100_0400 | COUNTERS[0] << 5 | COUNTERS[0]); // sub
        let back = (start - this.words.len() as i32) as u32 & 0x7_ffff;
        this.words.push(0xb500_0000 | back << 5 | COUNTERS[0]); // cbnz
        this
    }

    /// One or two instructions of a kind that goes on behind them.
    fn plain(&mut self) {
        let [d, n, m, a] = [0; 4].map(|_| self.register());
        let small = self.random.below(64);
        let word = match self.random.below(21) {
            0 => 0x8b00_0000 | m << 16 | n << 5 | d, // add x
            1 => 0x4b00_0000 | m << 16 | n << 5 | d, // sub w
            2 => 0xca00_0000 | m << 16 | small << 10 | n << 5 | d, // eor x, lsl
            3 => 0x9b00_0000 | m << 16 | a << 10 | n << 5 | d, // madd
            4 => 0xab00_0000 | m << 16 | n << 5 | d, // adds x
            5 => 0xeb00_0000 | m << 16 | n << 5 | d, // subs x
            6 => 0x9a00_0000 | m << 16 | n << 5 | d, // adc
            7 => 0x9a80_0000 | m << 16 | self.random.below(14) << 12 | n << 5 | d, // csel
            8 => 0xf940_0000 | small << 10 | BASE << 5 | d, // ldr x
            9 => 0xf900_0000 | small << 10 | BASE << 5 | d, // str x
            10 => {
                0xa940_0000 | (small % 32) << 15 | m << 10 | BASE << 5 | if d == m { 23 } else { d }
            } // ldp
            11 => 0xa900_0000 | (small % 32) << 15 | m << 10 | BASE << 5 | d, // stp
            12 => 0x4ee0_8400 | m << 16 | n << 5 | d, // add v.2d
            13 => 0x4e08_1c00 | n << 5 | d,          // ins v.d[0], x
            14 => 0x3dc0_0000 | small << 10 | BASE << 5 | d, // ldr q
            15 => 0x3d80_0000 | small << 10 | BASE << 5 | d, // str q
            16 => 0x4820_7c00 | even(m) << 16 | BASE << 5 | even(d), // casp x
            17 => 0xf820_0000 | m << 16 | BASE << 5 | d, // ldadd x
            18 => 0x3a00_080d | n << 5,              // setf8, which is done by a call
            19 => 0x2e20_9c00 | m << 16 | n << 5 | d, // pmul v.8b, by a call too
            // A loop of these leaves the window in the end, and faults.
            _ => 0xf840_0400 | ((small & !1) * 8) << 12 | BASE << 5 | d, // ldr x, [x22], #n
        };
        self.words.push(word);
    }

    fn block(&mut self, depth: usize) {
        for _ in 0..1 + self.random.below(3) {
            for _ in 0..self.random.below(8) {
                self.plain();
            }
            match self.random.below(7) {
                0 | 1 if depth < COUNTERS.len() => self.repeat(depth),
                2 => self.skip(depth),
                3 => {
                    self.calls.push(self.words.len());
                    self.words.push(0);
                }
                4 if depth < COUNTERS.len() && self.words.len() < 600 => self.switch(depth),
                _ => {}
            }
        }
    }

    /// One of four blocks, by a register, as compilers do it: with a check that a table has it, or
    /// without.
    fn switch(&mut self, depth: usize) {
        let index = self.register();
        self.words.push(0x9240_0400 | index << 5 | 23); // and x23, index, #3
        if self.random.below(2) == 0 {
            self.words.push(0xf100_0eff); // cmp x23, #3
            self.words.push(0x5400_0008); // b.hi, to itself, which it never does
        }
        let table = self.words.len();
        self.words.push(0);
        // Bytes that count words, or words that count bytes.
        let form = self.random.below(3);
        self.words.extend(match form {
            // ldrb w24, [x24, x23]; adr x25, behind the br; add x24, x25, x24, lsl #2; br x24
            0 => [0x3877_6b18, 0x1000_0079, 0x8b18_0b38, 0xd61f_0300],
            // The same, but add x25, ..; br x25.
            1 => [0x3877_6b18, 0x1000_0079, 0x8b18_0b39, 0xd61f_0320],
            // ldrsw x24, [x24, x23, lsl #2]; adr x25, ..; add x25, x25, x24; br x25
            _ => [0xb8b7_7b18, 0x1000_0079, 0x8b18_0339, 0xd61f_0320],
        });
        let base = self.words.len();
        let mut entries = [0_u8; 4];
        let mut ends = Vec::new();
        for entry in &mut entries {
            // A table of bytes reaches 255 words.
            if self.words.len() - base < 250 {
                *entry = (self.words.len() - base) as u8;
                self.cases.push(self.words.len() as u32);
                self.words.push(0x9100_079c); // add x28, x28, #1
                self.block(depth + 1);
                ends.push(self.words.len());
                self.words.push(0);
            }
        }
        for end in ends {
            self.words[end] = 0x1400_0000 | (self.words.len() - end) as u32;
        }
        self.words[table] = adr(24, table, self.tables.len());
        if form == 2 {
            let entries = entries.map(|words| u32::from(words) * 4);
            self.tables.extend(entries.map(u32::to_le_bytes).concat());
        } else {
            self.tables.extend(entries);
        }
    }

    /// A loop: its counter goes down to 0.
    fn repeat(&mut self, depth: usize) {
        let counter = COUNTERS[depth];
        let turns = 1 + self.random.below(3);
        self.words.push(0xd280_0000 | turns << 5 | counter);
        let start = self.words.len();
        self.block(depth + 1);
        let back = |from: usize| (start as i32 - from as i32) as u32 & 0x7_ffff;
        if self.random.below(2) == 0 {
            self.words.push(0xf100_0400 | counter << 5 | counter); // subs
            self.words.push(0x5400_0001 | back(self.words.len()) << 5); // b.ne
        } else {
            self.words.push(0xd100_0400 | counter << 5 | counter); // sub
            self.words
                .push(0xb500_0000 | back(self.words.len()) << 5 | counter); // cbnz
        }
    }

    /// A branch over a block, on a condition or a register.
    fn skip(&mut self, depth: usize) {
        let (condition, register) = (self.random.below(14), self.register());
        let on_flags = self.random.below(2) == 0;
        if on_flags {
            for _ in 0..self.random.below(4) {
                let (n, m) = (self.register(), self.register());
                let rest = self.random.below(14) << 12 | n << 5 | self.random.below(16);
                // ccmp x, ccmp w with a constant, or ccmn x
                let kind = [0xfa40_0000, 0x7a40_0800, 0xba40_0000][self.random.below(3) as usize];
                self.words.push(kind | m << 16 | rest);
            }
        }
        let at = self.words.len();
        self.words.push(0);
        self.block(depth);
        let over = (self.words.len() - at) as u32;
        self.words[at] = if on_flags {
            0x5400_0000 | over << 5 | condition
        } else {
            0x3600_0000 | over << 5 | register // tbz #0
        };
    }

    fn empty(seed: u64) -> Program {
        Program {
            words: Vec::new(),
            calls: Vec::new(),
            tables: Vec::new(),
            cases: Vec::new(),
            random: Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
        }
    }

    fn random(seed: u64) -> Program {
        let mut this = Program::empty(seed);
        this.block(0);
        let end = this.words.len();
        this.words.push(0);
        let function = this.words.len();
        for _ in 0..3 {
            this.plain();
        }
        this.words.push(0xd65f_03c0); // ret
        this.words[end] = 0x1400_0000 | (this.words.len() - end) as u32; // b to the end
        for call in core::mem::take(&mut this.calls) {
            this.words[call] = 0x9400_0000 | (function - call) as u32;
        }
        this
    }
}

/// `adr`, at a word, of a place in the tables.
fn adr(register: u32, at: usize, table: usize) -> u32 {
    let bytes = TABLES_AT + table as i64 - at as i64 * 4;
    0x1000_0000 | (bytes as u32 & 3) << 29 | (bytes as u32 >> 2 & 0x7_ffff) << 5 | register
}

fn start(seed: u64) -> (State, Box<[u8; WINDOW_BYTES]>) {
    let mut random = Random(seed + 77);
    let mut number = || u64::from(random.below(!0)) << 32 | u64::from(random.below(!0));
    let mut x = std::array::from_fn(|_| number());
    x[BASE as usize] = WINDOW_AT + WINDOW_BYTES as u64 - 1040;
    let state = State {
        x,
        sp: WINDOW_AT + 4096,
        pc: CODE_AT,
        nzcv: 0b0110 << 28,
        v: std::array::from_fn(|_| u128::from(number()) << 64 | u128::from(number())),
        fpcr: 0,
        fpsr: 0,
    };
    (state, Box::new(std::array::from_fn(|at| (at * 7) as u8)))
}

type Ended = (Outcome, State, Box<[u8; WINDOW_BYTES]>);

fn run(tester: &mut Tester<Either>, (words, tables): (&[u32], &[u8]), seed: u64) -> Ended {
    let (mut state, mut bytes) = start(seed);
    bytes[..tables.len()].copy_from_slice(tables);
    TABLES.set(tables.to_vec());
    let mut window = Window {
        at: WINDOW_AT,
        bytes: &mut bytes,
    };
    let outcome = tester.run(words, &mut state, &mut window);
    if !matches!(outcome, Outcome::Done | Outcome::Undefined) {
        // A fault may find old flags, if they are overwritten before anything reads them.
        state.nzcv = 0;
    }
    (outcome, state, bytes)
}

#[test]
fn registers_kept_elsewhere_are_the_same_registers() {
    for plan in plans() {
        let either = Either {
            translator: Translator::new(plan.clone()),
            plan: plan.clone(),
        };
        let mut tester = Tester::new(either, plan).unwrap();
        let (mut faults, mut done, mut interruptions) = (0, 0, 0);
        let (mut with_switches, mut in_unit, mut by_lookup) = (0, 0, 0);
        for seed in 1..400 {
            let Program {
                mut words,
                tables,
                cases,
                ..
            } = Program::random(seed);
            words.push(0xd503_201f); // nop
            let mut marked = words.clone();
            marked.extend([0, MARK]);
            let expected = run(&mut tester, (&marked, &tables), seed);
            // Where the marked words end, there is one more that is undefined.
            let expected = (
                match expected.0 {
                    Outcome::Undefined => Outcome::Done,
                    other => other,
                },
                expected.1,
                expected.2,
            );
            faults += u32::from(expected.0 != Outcome::Done);
            done += u32::from(expected.0 == Outcome::Done);
            ENTRIES.take();
            let result = run(&mut tester, (&words, &tables), seed);
            if !cases.is_empty() {
                let gone_to = expected.1.x[28].wrapping_sub(start(seed).0.x[28]);
                let asked_for = |at: &u32| ENTRIES.with_borrow(|entries| entries.contains(at));
                with_switches += 1;
                by_lookup += u32::from(gone_to > 0 && cases.iter().any(asked_for));
                in_unit += u32::from(gone_to > 0 && !cases.iter().any(asked_for));
            }
            assert!(
                result == expected,
                "seed {seed}: {:?}\n{:#x?}\nand not {:?}\n{:#x?}\n{words:#010x?}",
                result.0,
                result.1,
                expected.0,
                expected.1
            );
            if seed % 8 != 0 {
                continue;
            }
            // Every host instruction of the first turns, and then some.
            for after in (1..).map(|n: u32| if n < 600 { n } else { 600 + (n - 600) * 37 }) {
                tester.interrupt_after(after);
                let result = run(&mut tester, (&words, &tables), seed);
                if !tester.was_interrupted() || after > 5000 {
                    break;
                }
                interruptions += 1;
                assert!(
                    result == expected,
                    "seed {seed} interrupted after {after}: {:?}\n{:#x?}\nand not {:?}\n{:#x?}\n{words:#010x?}",
                    result.0,
                    result.1,
                    expected.0,
                    expected.1
                );
            }
        }
        let mapped = MAPPED.load(Ordering::Relaxed);
        let switches = SWITCHES.load(Ordering::Relaxed);
        println!(
            "{faults} faults, {done} done, {interruptions} interruptions, {mapped} units with maps, \
             {switches} tables, {with_switches} with switches: {in_unit} went to cases in the unit, \
             {by_lookup} out of it"
        );
        // Else this says nothing about switches. Some of those in the unit may be lookups that found a way in.
        assert!(in_unit * 10 > with_switches && by_lookup * 10 > with_switches);
        assert!(switches > 200);
        assert!(faults > 20 && done > 200 && mapped > 200 && interruptions > 2000);
    }
}

/// What an interrupt or a fault finds is what the instructions one at a time have between two of them, so
/// also what has just come to a host register, or goes back from one.
#[test]
fn whoever_stops_a_program_finds_its_registers() -> Result<(), String> {
    stop_everywhere(1000..1060, Program::random)
}

/// The same where vector registers change places inside a stretch.
#[test]
fn whoever_stops_a_long_stretch_finds_its_registers() -> Result<(), String> {
    stop_everywhere(1..17, Program::long)
}

fn stop_everywhere(seeds: Range<u64>, program: fn(u64) -> Program) -> Result<(), String> {
    for plan in plans() {
        let either = Either {
            translator: Translator::new(plan.clone()),
            plan: plan.clone(),
        };
        let mut tester = Tester::new(either, plan).map_err(|error| format!("{error:?}"))?;
        for seed in seeds.clone() {
            let Program { words, tables, .. } = program(seed);
            let (state, mut memory) = start(seed);
            memory[..tables.len()].copy_from_slice(&tables);
            TABLES.set(tables);
            let program = Case {
                words,
                state,
                memory,
            };
            if let Some(wrong) = compare_program(&mut tester, &program) {
                return Err(format!("seed {seed}: {wrong}\n{:#010x?}", program.words));
            }
        }
    }
    Ok(())
}

/// A loop with a map of its own around a switch, whose last case is `apart` words behind the others.
fn switch_with_cases_apart(apart: usize) -> (Vec<u32>, Vec<u8>) {
    const LOOP: usize = 1;
    let mut words = vec![
        0xd280_0114, // mov x20, #8
        0x8b05_0084, // loop: add x4, x4, x5
        0x8b06_00a5, // add x5, x5, x6
        0x8b07_00c6, // add x6, x6, x7
        0x8b04_00e7, // add x7, x7, x4
        0x9240_0697, // and x23, x20, #3
    ];
    let away = |at: usize, to: usize| (to as i32 - at as i32) as u32;
    words.push(adr(24, 6, 4)); // adr x24, table
    words.push(0xb8b7_7b18); // ldrsw x24, [x24, x23, lsl #2]
    words.push(0x1000_0079); // adr x25, the first case
    words.push(0x8b18_0339); // add x25, x25, x24
    words.push(0xd61f_0320); // br x25
    let b = |at, to| 0x1400_0000 | away(at, to) & 0x3ff_ffff;
    let end = 17;
    for case in 0..3 {
        // add x4, x4, #case + 1; b end
        words.push(0x9100_0484 + (case << 10));
        words.push(b(words.len(), end));
    }
    words.push(0xd100_0694); // end: sub x20, x20, #1
    words.push(0xb500_0014 | (away(end + 1, LOOP) & 0x7_ffff) << 5); // cbnz x20, loop
    let last = 25 + apart;
    words.push(b(words.len(), last + 2)); // b, to the end of all
    words.resize(last - 1, 0xd503_201f);
    words.push(0x1400_0000); // b, to itself: what a case begins behind
    words.push(0x9100_1084); // add x4, x4, #4
    words.push(b(last + 1, end));
    // The first entry is nobody's.
    let table = [1, 0, 8, 16, (last as u32 - 11) * 4];
    (words, table.map(u32::to_le_bytes).concat())
}

#[test]
fn a_switch_keeps_its_registers_however_far_apart_its_cases_are() {
    for plan in plans() {
        let either = Either {
            translator: Translator::new(plan.clone()),
            plan: plan.clone(),
        };
        let mut tester = Tester::new(either, plan).unwrap();
        // The longest table, and one entry more or less.
        for apart in [0, 200, 1009, 1010, 1011, 2000, 4000] {
            let (mut words, table) = switch_with_cases_apart(apart);
            let mut marked = words.clone();
            marked.extend([0, MARK]);
            words.push(0xd503_201f); // nop
            let expected = run(&mut tester, (&marked, &table), 1);
            let result = run(&mut tester, (&words, &table), 1);
            assert_eq!(expected.0, Outcome::Undefined, "{apart}");
            assert_eq!(result.0, Outcome::Done, "{apart}");
            assert_eq!(
                (&result.1.x, result.1.sp),
                (&expected.1.x, expected.1.sp),
                "{apart}"
            );
        }
    }
}

/// The unit goes by the index, and not by the address that was made of it.
#[test]
fn a_switch_that_a_debugger_changes_goes_where_its_register_says() {
    let mut words = vec![
        0x9240_0417,   // and x23, x0, #3
        adr(24, 1, 4), // adr x24, table
        0x3877_6b18,   // ldrb w24, [x24, x23]
        0x1000_0079,   // adr x25, the first case
        0x8b18_0b39,   // add x25, x25, x24, lsl #2
        0xd61f_0320,   // br x25
    ];
    for case in 0..4 {
        words.push(0x9100_0484 + (case << 10)); // add x4, x4, #case + 1
        words.push(0x1400_0000 | (7 - 2 * case)); // b, to the end
    }
    // Behind four bytes, as a table at the start can't be read here.
    let tables = [0, 0, 0, 0, 0, 2, 4, 6];
    for plan in plans() {
        let either = Either {
            translator: Translator::new(plan.clone()),
            plan: plan.clone(),
        };
        let mut tester = Tester::new(either, plan).unwrap();
        let (state, mut memory) = start(1);
        memory[..8].copy_from_slice(&tables);
        TABLES.set(tables.to_vec());
        let program = Case {
            words: words.clone(),
            state,
            memory,
        };
        assert_eq!(compare_changed(&mut tester, &program), None);
    }
}

/// What makes an instruction that adds something to a register, and one that puts it in a general register.
type Words = (fn(u32) -> u32, fn(u32, u32) -> u32);

/// A loop that hardly uses `register`, so that it stays in the vCPU there, and in it one that reads it and calls a
/// function that writes it. The inner loop gives it the host register that it has in the plan: whoever comes back
/// from the function finds it there, and the inner loop counts on the vCPU to have it as well.
///
/// `often` is what the outer loop uses instead, and `others` are those that have a host register in the plan, but
/// for X20, which counts.
fn loop_that_gives_a_register_back(
    register: u32,
    (add, read): Words,
    often: u32,
    others: &[u32],
) -> Vec<u32> {
    let mut words = vec![0xd280_0075]; // mov x21, #3
    let outer = words.len();
    for &other in others {
        words.extend([add(other); 6]);
    }
    words.extend([add(often); 24]);
    let skip = words.len();
    words.extend([0, 0xd280_0094]); // tbnz x21, #5, over the inner loop; mov x20, #4
    let inner = words.len();
    words.extend([0, read(register, 4), read(register, 5)]); // bl
    // These keep their places, so that `often` has the first of those that the inner loop does without.
    let first = others.iter().filter(|&&other| other < often);
    words.extend(first.zip(6..).map(|(&other, to)| read(other, to)));
    let back = |from: usize, to: usize| (to as i32 - from as i32) as u32 & 0x7_ffff;
    words.push(0xd100_0694); // sub x20, x20, #1
    words.push(0xb500_0014 | back(words.len(), inner) << 5); // cbnz x20, inner
    words[skip] = 0x3728_0015 | ((words.len() - skip) as u32 & 0x3fff) << 5;
    words.push(read(register, 4));
    words.push(0xd100_06b5); // sub x21, x21, #1
    words.push(0xb500_0015 | back(words.len(), outer) << 5); // cbnz x21, outer
    words.push(0x1400_0003); // b, to the end
    words[inner] = 0x9400_0000 | (words.len() - inner) as u32;
    words.extend([add(register), 0xd65f_03c0]); // ret
    words
}

#[test]
fn a_loop_finds_what_a_function_wrote_to_a_register_that_only_the_outer_one_keeps_in_the_vcpu() {
    for plan in plans() {
        let is_macos = plan == Plan::for_macos(plan.features);
        let either = Either {
            translator: Translator::new(plan.clone()),
            plan: plan.clone(),
        };
        let mut tester = Tester::new(either, plan).unwrap();
        let general: Words = (
            |n| 0x9100_4000 | n << 5 | n,      // add n, n, #16
            |n, to| 0x9100_0000 | n << 5 | to, // add to, n, #0
        );
        let vector: Words = (
            |n| 0x4ee0_8400 | n << 16 | n << 5 | n, // add n.2d, n.2d, n.2d
            |n, to| 0x4e08_3c00 | n << 5 | to,      // umov to, n.d[0]
        );
        // Those with a host register in the plan, and as many more as the units have of their own.
        let homes: &[u32] = if is_macos {
            &[0, 1, 8, 9, 10, 19, 29, 30, 31]
        } else {
            &[0, 1, 2, 8, 9, 16, 19, 29, 30, 31]
        };
        let without = |homes: &[u32], register| -> Vec<u32> {
            let others = homes.iter().copied();
            others.filter(|&other| other != register).collect()
        };
        let vectors = [0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20];
        let cases = [
            loop_that_gives_a_register_back(19, general, 3, &without(homes, 19)),
            loop_that_gives_a_register_back(31, general, 3, &without(homes, 31)),
            loop_that_gives_a_register_back(16, vector, 8, &without(&vectors, 16)),
        ];
        for (case, mut words) in cases.into_iter().enumerate() {
            let mut marked = words.clone();
            marked.extend([0, MARK]);
            words.push(0xd503_201f); // nop
            let expected = run(&mut tester, (&marked, &[]), 1);
            let result = run(&mut tester, (&words, &[]), 1);
            assert_eq!(expected.0, Outcome::Undefined, "case {case}");
            assert_eq!(result.0, Outcome::Done, "case {case}");
            assert_eq!(
                (result.1.x, result.1.sp, result.1.v),
                (expected.1.x, expected.1.sp, expected.1.v),
                "case {case}"
            );
        }
    }
}

/// Two branches over instructions that use registers without a host register in the plan. The first one's target wants
/// X12, which only the other way has used, and the second one's wants X13 in the vCPU, where the next unit looks for it.
const BRANCHES: [u32; 9] = [
    0xb400_0062, // cbz x2, over two
    0x9100_418c, // add x12, x12, #16
    0x9100_418c, // add x12, x12, #16
    0x8b0c_0183, // add x3, x12, x12
    0x8b03_01ad, // add x13, x13, x3
    0xb400_0064, // cbz x4, over two
    0x8b0c_01a5, // add x5, x13, x12
    0x8b0d_00a5, // add x5, x5, x13
    0xd503_201f, // nop
];

/// A register is loaded or stored before the branch, and the branch leads right to its target: no code lies behind that of
/// the last word. Whoever stops the program on either way finds the registers.
#[test]
fn a_branch_whose_target_wants_a_register_moved_is_one_jump() {
    for plan in plans() {
        let mut unit = Unit::default();
        let mut translator = Translator::new(plan.clone());
        let (hints, peek) = (Hints::NONE, &mut NoPeek);
        translator.translate(&BRANCHES, 0, Ctx(0), &hints, peek, &mut unit);
        assert!(unit.maps.len() > 1, "no register came home");
        let in_order = unit.side.is_sorted_by_key(|row| row.word);
        assert!(in_order, "{:#?}", unit.side);
        let mut tester = Tester::new(translator, plan).unwrap();
        for ways in 0..4 {
            let (mut state, memory) = start(ways);
            (state.x[2], state.x[4]) = (ways & 1, ways >> 1);
            let program = Case {
                words: BRANCHES.to_vec(),
                state,
                memory,
            };
            let wrong = compare_program(&mut tester, &program);
            assert!(wrong.is_none(), "ways {ways}: {}", wrong.unwrap());
        }
    }
}

/// A branch by flags that both ways overwrite, the one straight on after it has read them once more. Three registers without a host
/// register in the plan have changed before it: more than are stored in front of a branch.
const LEAVES: [u32; 16] = [
    0x9100_418c, // add x12, x12, #16
    0x9100_41ad, // add x13, x13, #16
    0x9100_41ce, // add x14, x14, #16
    0x8b0d_018c, // add x12, x12, x13
    0x8b0e_01ad, // add x13, x13, x14
    0x8b0c_01ce, // add x14, x14, x12
    0xeb04_007f, // cmp x3, x4
    0x5400_00cb, // b.lt, over five
    0x8b0d_0183, // add x3, x12, x13
    0x9a9f_b7e5, // cset x5, ge
    0x8b05_01c6, // add x6, x14, x5
    0xeb05_019f, // cmp x12, x5
    0x1400_0003, // b, to the end
    0xeb06_00bf, // cmp x5, x6
    0x8b0c_00a5, // add x5, x5, x12
    0xd503_201f, // nop
];

/// Where the unit ends in front of the branch's target, they are stored in a piece behind all other code. Until that is left the branch
/// is still to come, so whoever stops the program there has to find the flags that it goes by.
#[test]
fn a_branch_that_leaves_by_a_piece_has_its_flags_until_then() {
    const BRANCH: u32 = 7;
    for plan in plans() {
        let mut pieces = 0;
        for limit in 1..=LEAVES.len() as u32 {
            MOST.set(Some(limit));
            let mut either = Either {
                translator: Translator::new(plan.clone()),
                plan: plan.clone(),
            };
            let mut unit = Unit::default();
            let (hints, peek) = (Hints::NONE, &mut NoPeek);
            either.translate(&LEAVES, 0, Ctx(0), &hints, peek, &mut unit);
            // The flags, the registers and the jump.
            let rows = unit.side.iter().rev();
            let its = rows.take_while(|row| row.word == BRANCH).count();
            pieces += u32::from(its >= 3 && limit > BRANCH + 1);
            let mut tester = Tester::new(either, plan.clone()).unwrap();
            for less in [false, true] {
                let (mut state, memory) = start(1);
                (state.x[3], state.x[4]) = (2 - u64::from(less), 2);
                let program = Case {
                    words: LEAVES.to_vec(),
                    state,
                    memory,
                };
                let wrong = compare_program(&mut tester, &program);
                assert!(wrong.is_none(), "{limit}, {less}: {}", wrong.unwrap());
            }
        }
        assert!(pieces > 0, "no unit leaves by a piece at its end");
    }
}

/// Nearly every store of a register to its place, taken out of a unit, is missed: by the row behind it or by who
/// reads the place next. Else the test on every unit here says little. The few others store what is there.
#[test]
fn a_store_that_is_missing_is_told() {
    for plan in plans() {
        let (mut told, mut silent) = (0, 0);
        for seed in 1..60 {
            let words = Program::random(seed).words;
            let request = Request {
                words: &words,
                entry: 0,
                ctx: Ctx(0),
                tagged: &[],
                ends: &unit::Words::NONE,
                splits: &unit::Words::NONE,
                plan: &plan,
                limit: 512,
            };
            let mut unit = Unit::default();
            translate(&request, &mut NoPeek, &mut unit);
            assert_eq!(wrong(&unit, &words, &plan.map), [], "seed {seed}");
            // `mov [rbp + short], r64`, in a row of moves alone, which can be started again.
            let rows: Vec<_> = unit.side.windows(2).map(|w| (w[0], w[1].host)).collect();
            for (row, end) in rows {
                let at = row.host as usize;
                let [rex @ (0x48 | 0x4c), 0x89, operand, _] = unit.code[at..at + 4] else {
                    continue;
                };
                if operand & 0xc7 != 0x45 || row.commit != u16::MAX || (end - row.host) % 4 != 0 {
                    continue;
                }
                // `nop dword [rax + 0]`
                let store = [rex, 0x89, operand, unit.code[at + 3]];
                unit.code[at..at + 4].copy_from_slice(&[0x0f, 0x1f, 0x40, 0]);
                let found = wrong(&unit, &words, &plan.map);
                if found.is_empty() {
                    silent += 1;
                } else {
                    assert!(
                        found
                            .iter()
                            .all(|wrong| matches!(wrong.what, What::OldInVcpu(_))),
                        "{found:?}"
                    );
                    told += 1;
                }
                unit.code[at..at + 4].copy_from_slice(&store);
            }
        }
        println!("{told} of {} told", told + silent);
        assert!(told > 100 && silent * 4 < told);
    }
}
