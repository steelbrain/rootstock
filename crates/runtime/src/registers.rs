//! The ARM CPU's state between its place in memory and the host's registers.

use cache::{InRegion, Origin};
use state::{ARITHMETIC, Cpu, Flags, Plan, of_values, to_arm, to_eflags, wide};
use unit::{FlagsAt, Made, RegisterMap};

use crate::Frame;

/// A register map as what there is to copy, in few instructions: every way out of a unit does it, and most ways back in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Moves {
    /// An ARM register, by its place in [`unit::RegisterMap::x`], and the host's that has it. In a region one of the host's may have several.
    general: Few<(u8, u8), 32>,
    /// The same for vector registers, of which many that follow one another are in host registers that do so too.
    vector: Few<Run, 32>,
    /// What is [`unit::Home::Smallest`], where [`VECTOR`] says of the ARM register that it is one.
    smallest: Few<(u8, u8), 64>,
}

const VECTOR: u8 = 32;

/// So many vector registers from this one of ARM's and that one of the host's on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Run {
    arm: u8,
    host: u8,
    len: u8,
}

/// A list without an allocation. What is behind its end is as it was at first.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Few<T, const MOST: usize> {
    all: [T; MOST],
    len: u8,
}

impl<T: Copy + Default, const MOST: usize> Few<T, MOST> {
    fn new() -> Self {
        Few {
            all: [T::default(); MOST],
            len: 0,
        }
    }

    fn push(&mut self, what: T) {
        self.all[usize::from(self.len)] = what;
        self.len += 1;
    }

    fn iter(&self) -> core::iter::Copied<core::slice::Iter<'_, T>> {
        self.all[..usize::from(self.len)].iter().copied()
    }
}

impl Moves {
    pub(crate) fn of(map: &cache::Homes) -> Moves {
        let mut moves = Moves {
            general: Few::new(),
            vector: Few::new(),
            smallest: Few::new(),
        };
        let [x, v] = map.halves();
        for (arm, &home) in (0..).zip(x) {
            match home {
                cache::Homes::SLOT => {}
                cache::Homes::SMALLEST.. => moves.smallest.push((arm, home & 31)),
                host => moves.general.push((arm, host)),
            }
        }
        let mut run = Run::default();
        for (arm, &home) in (0..).zip(v) {
            match home {
                cache::Homes::SLOT => {}
                cache::Homes::SMALLEST.. => moves.smallest.push((VECTOR + arm, home & 31)),
                host if (run.arm + run.len, run.host + run.len) == (arm, host) => run.len += 1,
                host => {
                    if run.len != 0 {
                        moves.vector.push(run);
                    }
                    run = Run { arm, host, len: 1 };
                }
            }
        }
        if run.len != 0 {
            moves.vector.push(run);
        }
        moves
    }

    /// The places of a run, in [`Cpu::v`] and [`Frame::v`].
    fn places(run: Run) -> [core::ops::Range<usize>; 2] {
        [run.arm, run.host].map(|first| usize::from(first)..usize::from(first + run.len))
    }

    /// Every ARM register from the host's, and NZCV from where `flags` says.
    pub(crate) fn store(&self, cpu: &mut Cpu, frame: &mut Frame, flags: FlagsAt) {
        for (arm, host) in self.general.iter() {
            *general(cpu, arm.into()) = frame.gpr[usize::from(host)];
        }
        for [arm, host] in self.vector.iter().map(Moves::places) {
            cpu.v[arm].copy_from_slice(&frame.v[host]);
        }
        for (arm, host) in self.smallest.iter() {
            let bytes = frame.v[usize::from(host)].map(u64::to_le_bytes);
            let value = bytes.as_flattened().iter().copied().fold(u8::MAX, u8::min);
            match arm.checked_sub(VECTOR) {
                Some(arm) => cpu.v[usize::from(arm)] = [value.into(), 0],
                None => *general(cpu, arm.into()) = value.into(),
            }
        }
        store_flags(cpu, flags, frame.eflags);
        // One that is not masked did not happen to an instruction that was done.
        cpu.fpsr |= fpsr(cpu.fpcr, frame.mxcsr & frame.mxcsr >> MXCSR_MASKS);
        frame.mxcsr &= !MXCSR_FLAGS;
    }

    /// The host registers from the ARM CPU's. The others and EFLAGS stay.
    pub(crate) fn load(&self, frame: &mut Frame, cpu: &mut Cpu) {
        for (arm, host) in self.general.iter() {
            frame.gpr[usize::from(host)] = *general(cpu, arm.into());
        }
        for [arm, host] in self.vector.iter().map(Moves::places) {
            frame.v[host].copy_from_slice(&cpu.v[arm]);
        }
        frame.mxcsr = mxcsr(cpu.fpcr, cpu.fpsr);
    }
}

/// What [`Moves::store`] leaves of a stop in a region: registers that are nowhere, and NZCV if it is not made yet.
pub(crate) fn make(region: &InRegion, cpu: &mut Cpu, frame: &Frame, flags: FlagsAt) {
    let scratch = cpu.scratch;
    let of = |made, there: u64, cpu: &mut Cpu| match made {
        Made::Sum { reg, add } => frame.gpr[usize::from(reg)].wrapping_add_signed(add.into()),
        Made::Added(by) => there.wrapping_add_signed(by.into()),
        Made::Kept { word, add } => scratch[usize::from(word)].wrapping_add_signed(add.into()),
        Made::Register { arm, add } => general(cpu, arm.into()).wrapping_add_signed(add.into()),
        Made::Value(value) => value.cast_unsigned(),
        Made::Pc(at) => region.first.wrapping_add_signed(at.into()),
    };
    let registers = region.made.iter().filter(|made| made.0 < 32);
    for &(which, made) in registers {
        let there = *general(cpu, which.into());
        *general(cpu, which.into()) = of(made, there, cpu);
    }
    let mut operands = [0; RegisterMap::OPERANDS];
    for &(which, made) in &region.made {
        if let Some(operand) = operands.get_mut(usize::from(which).wrapping_sub(32)) {
            *operand = of(made, 0, cpu);
        }
    }
    if let Some(flags) = of_values(flags, &operands) {
        cpu.flags = flags;
    }
}

fn store_flags(cpu: &mut Cpu, flags: FlagsAt, eflags: u64) {
    if flags != FlagsAt::Saved {
        cpu.flags = Flags::at(flags, cpu.flags, eflags);
    }
}

/// Where the general registers and NZCV are at the start of a unit's row, short, for a host that takes an exception by itself
/// with the vector registers still in the CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Homes {
    /// The ARM register that each of the host's has, or [`Homes::NONE`].
    general: [u8; 16],
    flags: FlagsAt,
    /// [`Origin::low`].
    low: [u32; 2],
}

impl Homes {
    const NONE: u8 = u8::MAX;

    /// `None`: the vector registers are not where units meet, which `plan` says, or it is a region, which nobody goes on in.
    #[must_use]
    pub fn of(origin: &Origin, plan: &cache::Homes) -> Option<Homes> {
        if origin.region.is_some() {
            return None;
        }
        let [x, v] = origin.map.as_ref().unwrap_or(plan).halves();
        if v != plan.halves()[1] {
            return None;
        }
        let mut general = [Homes::NONE; 16];
        for (arm, &home) in (0..).zip(x) {
            match home {
                cache::Homes::SLOT => {}
                cache::Homes::SMALLEST.. => return None,
                host => general[usize::from(host)] = arm,
            }
        }
        Some(Homes {
            general,
            flags: origin.row.flags,
            low: origin.low,
        })
    }

    /// Whether `after` has all where this has it, but for one register.
    fn stays(&self, after: &Homes, but: Option<u8>) -> bool {
        let others = |homes: &Homes| {
            let but = |arm| if Some(arm) == but { Homes::NONE } else { arm };
            homes.general.map(but)
        };
        others(self) == others(after) && self.flags == after.flags
    }

    fn host(&self, arm: u8) -> Option<u8> {
        (0..)
            .zip(self.general)
            .find(|home| home.1 == arm)
            .map(|home| home.0)
    }

    /// The ARM CPU's state there, by the general registers and EFLAGS, but for PC and what floating point has noted in MXCSR.
    /// It can be done again, here or by the runtime, from the same registers.
    pub fn take(&self, cpu: &mut Cpu, gpr: &[u64; 16], eflags: u64) {
        for (&arm, value) in self.general.iter().zip(gpr) {
            if arm != Homes::NONE {
                *general(cpu, arm.into()) = *value;
            }
        }
        store_flags(cpu, self.flags, eflags);
    }

    /// Whether a vCPU can go to the start of that row with the flags and vector registers that it has now, or may have changed since
    /// it was there. `vectors` gives the host's, which have the ARM CPU's where `plan` says; few units ask for them.
    #[must_use]
    pub fn may_go_on(
        &self,
        cpu: &Cpu,
        plan: &cache::Homes,
        vectors: impl FnOnce() -> [[u64; 2]; 32],
    ) -> bool {
        has_flags(cpu, self.flags)
            && (self.low == [0; 2] || {
                let (there, [_, v]) = (vectors(), plan.halves());
                has_zeros(self.low, |arm| match v[arm] {
                    cache::Homes::SLOT => cpu.v[arm],
                    host => there[usize::from(host)],
                })
            })
    }

    /// The other half of [`Homes::take`]: the general registers to go to the start of that row with, and EFLAGS. It is for a vCPU
    /// that [may go there](Homes::may_go_on).
    pub fn give(&self, cpu: &mut Cpu, gpr: &mut [u64; 16]) -> u64 {
        for (&arm, to) in self.general.iter().zip(gpr) {
            if arm != Homes::NONE {
                *to = *general(cpu, arm.into());
            }
        }
        eflags(Frame::RESET.eflags, cpu, self.flags)
    }
}

/// An instruction that somebody does for a vCPU in place of its code, which changes one general register at most: where that finds
/// its registers, and where the vCPU goes on. The others stay where the CPU has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aside {
    before: Homes,
    after: Homes,
    /// The host address behind it.
    pub host: u64,
}

impl Aside {
    /// Of `origin`, whose next row is `behind`, if X`changed` is all that it changes. `None`: more is to be moved.
    #[must_use]
    pub fn of(
        origin: &Origin,
        behind: &Origin,
        changed: Option<u8>,
        plan: &cache::Homes,
    ) -> Option<Aside> {
        let alone = origin.row.len == 1 && behind.pc == origin.pc.wrapping_add(4);
        let (before, after) = (Homes::of(origin, plan)?, Homes::of(behind, plan)?);
        (alone && before.stays(&after, changed)).then_some(Aside {
            before,
            after,
            host: behind.start,
        })
    }

    /// The host's register that has X`arm` before it, or SP for 31. `None`: it is in [`Cpu`].
    #[must_use]
    pub fn from(&self, arm: u8) -> Option<u8> {
        self.before.host(arm)
    }

    /// The one that is to have it behind it.
    #[must_use]
    pub fn to(&self, arm: u8) -> Option<u8> {
        self.after.host(arm)
    }
}

/// The general registers from where units meet to the ARM CPU's.
pub fn take(cpu: &mut Cpu, gpr: &[u64; 16], plan: &Plan) {
    for (arm, host) in plan.general {
        *general(cpu, arm.into()) = gpr[usize::from(host)];
    }
}

/// The general registers to go to a unit with, where units meet.
pub fn give(gpr: &mut [u64; 16], cpu: &mut Cpu, plan: &Plan) {
    for (arm, host) in plan.general {
        gpr[usize::from(host)] = *general(cpu, arm.into());
    }
}

/// EFLAGS from the ARM CPU's flags, as a row with `flags` expects them. False: that can't be told.
///
/// Where the row has them in memory, EFLAGS stay: the code may have loaded the same flags there and go
/// on with them.
pub(crate) fn load_flags(frame: &mut Frame, cpu: &Cpu, flags: FlagsAt) -> bool {
    match flags {
        FlagsAt::Saved => return true,
        FlagsAt::SavedAnd(_) | FlagsAt::Of { .. } | FlagsAt::Chain { .. } | FlagsAt::Word => {
            return false;
        }
        _ => {}
    }
    frame.eflags = eflags(frame.eflags, cpu, flags);
    true
}

/// EFLAGS as [`load_flags`] makes them of those from before.
fn eflags(before: u64, cpu: &Cpu, flags: FlagsAt) -> u64 {
    match flags {
        FlagsAt::Saved | FlagsAt::SavedAnd(_) => before,
        _ => {
            let nzcv = to_arm(FlagsAt::Saved, cpu.flags, 0) | cpu.flags.intel();
            before & !ARITHMETIC | to_eflags(flags, nzcv)
        }
    }
}

/// Whether EFLAGS can have the ARM CPU's flags as a row with `flags` expects them. A program may have changed them since the row was
/// left, to some that its instruction never makes.
pub(crate) fn has_flags(cpu: &Cpu, flags: FlagsAt) -> bool {
    let nzcv = to_arm(FlagsAt::Saved, cpu.flags, 0);
    match flags {
        FlagsAt::Saved => true,
        FlagsAt::SavedAnd(_) | FlagsAt::Of { .. } | FlagsAt::Chain { .. } | FlagsAt::Word => false,
        // It clears Intel's.
        FlagsAt::FpCompare { .. } if cpu.flags.intel() != 0 => false,
        _ => to_arm(flags, cpu.flags, to_eflags(flags, nzcv)) == nzcv,
    }
}

/// Whether a vCPU may go on at a row with these `flags`, in a unit that counts on these [zeros](unit::Unit::low).
pub(crate) fn may_go_on(cpu: &Cpu, flags: FlagsAt, low: [u32; 2]) -> bool {
    has_flags(cpu, flags) && (low == [0; 2] || has_zeros(low, |arm| cpu.v[arm]))
}

/// Whether a vCPU of a wide machine may go on in the middle of a unit of EL1 or of EL0: what the unit has asked about an address before
/// holds for any that these registers have now, wherever the vCPU has got them (docs/interfaces.md, section 8).
#[must_use]
pub fn have_been_asked(cpu: &Cpu, el1: bool) -> bool {
    let number = if el1 {
        wide::KERNELS_NUMBER
    } else {
        wide::USERS_NUMBER
    };
    let asks = |va: u64| (va >> wide::NUMBER) as u8 == number;
    !asks(cpu.sp) && !cpu.x.iter().any(|&va| asks(va))
}

/// Whether the vector registers have the zeros that a unit [counts on](unit::Unit::low). A program may have changed them since the
/// vCPU was there, or the vCPU has come there by another unit, which counts on none.
fn has_zeros([from_32, from_64]: [u32; 2], value: impl Fn(usize) -> [u64; 2]) -> bool {
    (0..32).all(|arm| {
        let [low, high] = value(arm);
        let clear = |lows: u32, bits: u64| lows >> arm & 1 == 0 || bits == 0;
        clear(from_32, low >> 32 | high) && clear(from_64, high)
    })
}

/// The frame a unit is entered with, by where units meet.
pub(crate) fn enter(frame: &mut Frame, cpu: &mut Cpu, between: &Moves, host: u64) {
    between.load(frame, cpu);
    frame.eflags = Frame::RESET.eflags;
    frame.rip = host;
}

/// The same in the middle of it, by where the registers are there, for a row that says so and whose flags [`has_flags`] is true of.
pub(crate) fn enter_row(
    frame: &mut Frame,
    cpu: &mut Cpu,
    moves: &Moves,
    flags: FlagsAt,
    start: u64,
) {
    moves.load(frame, cpu);
    frame.eflags = Frame::RESET.eflags;
    load_flags(frame, cpu, flags);
    frame.rip = start;
}

/// X0 to X30, then SP, as [`unit::RegisterMap::x`] counts them.
fn general(cpu: &mut Cpu, at: usize) -> &mut u64 {
    cpu.x.get_mut(at).unwrap_or(&mut cpu.sp)
}

/// The exceptions that happened.
const MXCSR_FLAGS: u64 = 0x3f;
/// How far above them the bits are that mask them.
const MXCSR_MASKS: u32 = 7;
/// Denormal operands are zeros, and denormal results.
const MXCSR_ZERO_OPERANDS: u64 = 1 << 6;
const MXCSR_ZERO_RESULTS: u64 = 1 << 15;

/// FPCR.AH: numbers are as x86 has them.
const FPCR_AH: u32 = 1 << 1;

/// MXCSR for an FPCR and an FPSR: the rounding, no exception noted, and all masked but those after which x86's
/// answer is not ARM's. These lead to [`crate::Left::Float`].
///
/// An invalid operation gives another NaN than ARM's. With FPCR.FZ set, ARM takes denormal operands
/// and results for zero, as x86's own modes for that do; but those tell of it otherwise: of an operand not at all, and
/// of a result that it is inexact as well. So what they are for is trapped, until FPSR has the bits: they stay until a
/// program clears them, and from then on there is nothing to tell, and the modes are on. A loop over
/// denormal numbers traps once, and not for each of them. While operands trap, so does a division by zero, which x86
/// finds before the denormal number that is divided.
///
/// The bit for an inexact result has to be there for either mode: an operation on an operand taken for zero can still trap for its
/// result, and x86 has noted that it is inexact before that. Nearly every sum sets it.
///
/// So this goes by FPSR too, and is made anew wherever a program may have written that: [`Moves::load`] is behind all that Rust
/// does, and a unit's own write of FPSR leaves the unit if a mode is on.
///
/// x86 rounds a result before it looks whether it is denormal, in its mode too. Translated code looks for that.
///
/// With FPCR.AH numbers are as x86 has them. Then all is masked, and FIZ and FZ are x86's two modes, whatever FPSR has.
fn mxcsr(fpcr: u32, fpsr: u32) -> u64 {
    const FIZ: u32 = 1 << 0;
    const FLUSHES: u32 = 1 << 24;
    const INEXACT: u32 = 1 << 4;
    const MET_DENORMAL: u32 = 1 << 7 | INEXACT;
    const UNDERFLOWED: u32 = 1 << 3 | INEXACT;
    let rounding = match fpcr >> 22 & 3 {
        0 => 0,
        // Up and down have each other's number.
        1 => 2,
        2 => 1,
        _ => 3,
    };
    // Invalid, denormal operand, division by zero, overflow, underflow, inexact.
    let (mut masked, mut modes) = (0b11_1110, 0);
    if fpcr & FPCR_AH != 0 {
        masked = MXCSR_FLAGS;
        if fpcr & FIZ != 0 {
            modes |= MXCSR_ZERO_OPERANDS;
        }
        if fpcr & FLUSHES != 0 {
            modes |= MXCSR_ZERO_RESULTS;
        }
    } else if fpcr & FLUSHES != 0 {
        if fpsr & MET_DENORMAL == MET_DENORMAL {
            modes |= MXCSR_ZERO_OPERANDS;
        } else {
            masked &= !0b110;
        }
        if fpsr & UNDERFLOWED == UNDERFLOWED {
            modes |= MXCSR_ZERO_RESULTS;
        } else {
            masked &= !0b1_0000;
        }
    }
    masked << MXCSR_MASKS | rounding << 13 | modes
}

/// FPSR's cumulative bits for the exceptions in MXCSR.
///
/// "Denormal operand" has none: ARM's Input Denormal says that such an operand was taken for zero,
/// which is when x86 does not report it. With FPCR.AH it is for one that was not, as on x86.
fn fpsr(fpcr: u32, mxcsr: u64) -> u32 {
    // Invalid is bit 0 in both. Division by zero, overflow, underflow and inexact are one bit lower.
    let denormal = if fpcr & FPCR_AH != 0 {
        mxcsr >> 1 & 1
    } else {
        0
    };
    (mxcsr & 1 | mxcsr >> 1 & 0x1e | denormal << 7) as u32
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use state::Features;
    use unit::{Home, HostFlags, How};

    use super::*;

    #[test]
    fn many_registers_may_be_in_one_of_the_hosts() {
        let mut map = Plan::new(Features::default()).map;
        map.x = [Home::Reg(3); 32];
        let (mut cpu, mut frame) = filled(5);
        Moves::of(&cache::Homes::of(&map)).store(&mut cpu, &mut frame, FlagsAt::Saved);
        assert_eq!(cpu.x[..31], [frame.gpr[3]; 31]);
    }

    #[test]
    fn a_regions_registers_are_worked_out_from_what_the_stop_has() {
        const PAGE: u64 = 0x1_0000_4000;
        let mut map = Plan::new(Features::default()).map;
        let made = [
            (0, Made::Sum { reg: 3, add: -16 }),
            (9, Made::Added(8)),
            (17, Made::Value(i64::MIN)),
            (18, Made::Kept { word: 7, add: 1 }),
            (30, Made::Pc(-4)),
            (31, Made::Sum { reg: 3, add: 0 }),
            (32, Made::Register { arm: 31, add: 1 }),
            (33, Made::Sum { reg: 3, add: 2 }),
        ];
        for (arm, _) in &made[..6] {
            map.x[*arm as usize] = Home::Made;
        }
        let (mut cpu, mut frame) = filled(5);
        let (nine, three) = (cpu.x[9], frame.gpr[3]);
        cpu.scratch[7] = 41;
        let flags = FlagsAt::Of {
            how: How::Sub,
            wide: true,
        };
        Moves::of(&cache::Homes::of(&map)).store(&mut cpu, &mut frame, flags);
        let region = InRegion {
            first: PAGE,
            made: made.to_vec(),
        };
        make(&region, &mut cpu, &frame, flags);
        assert_eq!(cpu.x[0], three.wrapping_sub(16));
        assert_eq!(cpu.x[9], nine.wrapping_add(8));
        assert_eq!((cpu.x[17], cpu.x[30]), (1 << 63, PAGE - 4));
        assert_eq!(cpu.x[18], 42);
        assert_eq!(cpu.sp, three);
        // One less than the other: N, and neither Z, C nor V.
        assert_eq!(to_arm(FlagsAt::Saved, cpu.flags, 0), 1 << 31);
    }

    fn plans() -> [Plan; 4] {
        let [few, all] = [Features::default(), Features::AVX512];
        [
            Plan::new(few),
            Plan::new(all),
            Plan::for_macos(few),
            Plan::for_macos(all),
        ]
    }

    /// Other bits in every register.
    fn filled(seed: u64) -> (Cpu, Frame) {
        let (mut cpu, mut frame) = (Cpu::RESET, Frame::RESET);
        let mut next = Numbers(seed);
        cpu.x.fill_with(|| next.next());
        cpu.sp = next.next();
        cpu.v.fill_with(|| [next.next(), next.next()]);
        frame.gpr.fill_with(|| next.next());
        frame.v.fill_with(|| [next.next(), next.next()]);
        (cpu, frame)
    }

    #[test]
    fn an_instruction_done_aside_leaves_all_registers_but_its_own_where_they_are() {
        let mut before = Homes {
            general: [Homes::NONE; 16],
            flags: FlagsAt::Saved,
            low: [0; 2],
        };
        for (arm, host) in [(0, 7), (1, 6), (19, 12)] {
            before.general[host] = arm;
        }
        assert!(before.stays(&before, None));
        assert!(before.stays(&before, Some(1)));
        // X1 goes to another place, or to memory.
        let mut moved = before;
        moved.general.swap(6, 9);
        assert_eq!((before.host(1), moved.host(1)), (Some(6), Some(9)));
        let mut away = before;
        away.general[6] = Homes::NONE;
        assert_eq!(away.host(1), None);
        for (one, other) in [(before, moved), (before, away), (away, before)] {
            assert!(one.stays(&other, Some(1)));
            assert!(!one.stays(&other, Some(19)));
            assert!(!one.stays(&other, None));
        }
        // X0 and X19 change places, or NZCV gets another one.
        let mut others = before;
        others.general.swap(7, 12);
        assert!(!before.stays(&others, Some(1)));
        let flags = FlagsAt::Logic;
        assert!(!before.stays(&Homes { flags, ..before }, Some(1)));
    }

    /// Different numbers, the same ones for the same start.
    struct Numbers(u64);

    impl Numbers {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mixed = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            mixed ^ mixed >> 27
        }

        /// A map such as a unit may have in the middle, with each register of the host's in it once at most.
        fn map(&mut self) -> RegisterMap {
            let mut homes = |hosts: u8| {
                let mut free: Vec<u8> = (0..hosts).collect();
                core::array::from_fn(|_| {
                    let (kind, which) = (self.next() % 8, self.next() as usize);
                    match kind {
                        0 => Home::Smallest(which as u8 % 32),
                        1..6 if !free.is_empty() => Home::Reg(free.swap_remove(which % free.len())),
                        _ => Home::Slot,
                    }
                })
            };
            RegisterMap {
                x: homes(16),
                v: homes(32),
                made: Vec::new(),
            }
        }
    }

    /// What a map means, a register at a time.
    fn check(map: &RegisterMap, seed: u64) {
        let smallest = |frame: &Frame, host: u8| -> u64 {
            let bytes = frame.v[usize::from(host)].map(u64::to_le_bytes);
            u64::from(*bytes.as_flattened().iter().min().unwrap())
        };
        let moves = Moves::of(&cache::Homes::of(map));
        let (mut cpu, mut frame) = filled(seed);
        let (mut before, held) = (cpu.clone(), frame.clone());
        moves.store(&mut cpu, &mut frame, FlagsAt::Saved);
        for (at, home) in map.x.iter().enumerate() {
            let is = match *home {
                Home::Reg(host) => held.gpr[usize::from(host)],
                Home::Smallest(host) => smallest(&held, host),
                Home::Slot | Home::Made => *general(&mut before, at),
            };
            assert_eq!(*general(&mut cpu, at), is, "X{at} from {home:?}");
        }
        for (at, home) in map.v.iter().enumerate() {
            let is = match *home {
                Home::Reg(host) => held.v[usize::from(host)],
                Home::Smallest(host) => [smallest(&held, host), 0],
                Home::Slot | Home::Made => before.v[at],
            };
            assert_eq!(cpu.v[at], is, "V{at} from {home:?}");
        }

        let (mut cpu, mut frame) = filled(seed + 1);
        let held = frame.clone();
        moves.load(&mut frame, &mut cpu);
        for host in 0..16 {
            let its = map.x.iter().position(|home| *home == Home::Reg(host));
            let host = usize::from(host);
            let is = its.map_or(held.gpr[host], |at| *general(&mut cpu, at));
            assert_eq!(frame.gpr[host], is, "general register {host}");
        }
        for host in 0..32 {
            let its = map.v.iter().position(|home| *home == Home::Reg(host));
            let host = usize::from(host);
            let is = its.map_or(held.v[host], |at| cpu.v[at]);
            assert_eq!(frame.v[host], is, "vector register {host}");
        }
    }

    #[test]
    fn every_register_comes_and_goes_as_the_map_says() {
        for plan in plans() {
            check(&plan.map, 1);
        }
        for home in [Home::Slot, Home::Smallest(31)] {
            let map = RegisterMap {
                x: [home; 32],
                v: [home; 32],
                made: Vec::new(),
            };
            check(&map, 2);
        }
        let mut numbers = Numbers(3);
        for seed in 0..2000 {
            check(&numbers.map(), seed);
        }
    }

    #[test]
    fn what_no_register_holds_is_worked_out() {
        let mut map = Plan::new(Features::default()).map;
        let mut frame = Frame::RESET;
        (map.v[3], frame.v[7]) = (Home::Reg(7), [0x0908_0706_0504_0302, 0xffff_ffff_ffff_ffff]);
        (map.x[2], map.v[1]) = (Home::Smallest(7), Home::Smallest(7));
        let mut cpu = Cpu::RESET;
        Moves::of(&cache::Homes::of(&map)).store(&mut cpu, &mut frame, FlagsAt::Saved);
        assert_eq!((cpu.x[2], cpu.v[1]), (2, [2, 0]));
    }

    #[test]
    fn what_is_loaded_is_stored_back() {
        for plan in plans() {
            let mut cpu = Cpu::RESET;
            (0..).zip(&mut cpu.x).for_each(|(at, x)| *x = 100 + at);
            cpu.sp = 7;
            (0..)
                .zip(&mut cpu.v)
                .for_each(|(at, v)| *v = [200 + at, 300 + at]);
            let mut frame = Frame::RESET;
            let before = cpu.clone();
            Moves::of(&cache::Homes::of(&plan.map)).load(&mut frame, &mut cpu);
            for (at, home) in plan.map.x.iter().enumerate() {
                if let Home::Reg(_) = home {
                    *general(&mut cpu, at) = 0;
                }
            }
            for (v, home) in cpu.v.iter_mut().zip(&plan.map.v) {
                if let Home::Reg(_) = home {
                    *v = [0; 2];
                }
            }
            Moves::of(&cache::Homes::of(&plan.map)).store(&mut cpu, &mut frame, FlagsAt::Saved);
            assert_eq!((cpu.x, cpu.sp, cpu.v), (before.x, before.sp, before.v));
        }
    }

    #[test]
    fn rounding_and_what_is_masked_follow_fpcr() {
        assert_eq!(mxcsr(0, 0), 0x1f00, "invalid operations trap");
        assert_eq!(mxcsr(1 << 22, 0) >> 13 & 3, 2, "towards plus infinity");
        assert_eq!(mxcsr(2 << 22, 0) >> 13 & 3, 1, "towards minus infinity");
        assert_eq!(mxcsr(3 << 22, 0) >> 13 & 3, 3, "towards zero");
        assert_eq!(
            mxcsr(1 << 24, 0),
            0x1400,
            "all that denormal numbers can cause"
        );
    }

    #[test]
    fn denormal_numbers_trap_until_fpsr_has_told_of_them() {
        const FZ: u32 = 1 << 24;
        let [operand, underflow, inexact] = [7, 3, 4].map(|bit| 1 << bit);
        let zeros = MXCSR_ZERO_OPERANDS;
        // Underflow is all that still traps, and with it on its own no operand is zero.
        assert_eq!(mxcsr(FZ, operand | inexact), 0x1700 | zeros);
        for told in [operand, underflow, inexact, operand | underflow] {
            assert_eq!(mxcsr(FZ, told), mxcsr(FZ, 0), "{told:#x}");
        }
        let results = mxcsr(FZ, underflow | inexact);
        assert_eq!(results, 0x1c00 | MXCSR_ZERO_RESULTS);
        let both = mxcsr(FZ, operand | underflow | inexact);
        assert_eq!(both, 0x1f00 | zeros | MXCSR_ZERO_RESULTS);
        assert_eq!(mxcsr(0, !0), mxcsr(0, 0), "ARM keeps denormal numbers");
    }

    #[test]
    fn exceptions_gather_in_fpsr_and_are_counted_once() {
        let mut cpu = Cpu::RESET;
        cpu.fpsr = 1 << 3;
        let plan = Plan::new(Features::default());
        let mut frame = Frame::RESET;
        frame.mxcsr |= 1 << 2 | 1 << 5;
        Moves::of(&cache::Homes::of(&plan.map)).store(&mut cpu, &mut frame, FlagsAt::Saved);
        assert_eq!(cpu.fpsr, 1 << 3 | 1 << 1 | 1 << 4);
        assert_eq!(frame.mxcsr, Frame::RESET.mxcsr);
    }

    #[test]
    fn each_exception_has_its_bit_but_a_denormal_operand_has_none() {
        // Invalid, denormal operand, division by zero, overflow, underflow, inexact.
        let bits = [1, 0, 1 << 1, 1 << 2, 1 << 3, 1 << 4];
        for (at, bit) in (0..).zip(bits) {
            assert_eq!(fpsr(0, 0x1f80 | 1 << at), bit, "MXCSR's bit {at}");
        }
        assert_eq!(fpsr(FPCR_AH, 1 << 1), 1 << 7, "but as x86 has them");
    }

    #[test]
    fn nothing_traps_where_numbers_are_as_x86_has_them() {
        const FZ: u32 = 1 << 24;
        let modes = [
            (0, 0),
            (1, MXCSR_ZERO_OPERANDS),
            (FZ, MXCSR_ZERO_RESULTS),
            (FZ | 1, MXCSR_ZERO_OPERANDS | MXCSR_ZERO_RESULTS),
        ];
        for (fpcr, modes) in modes {
            for told in [0, !0] {
                assert_eq!(mxcsr(FPCR_AH | fpcr, told), 0x1f80 | modes, "{fpcr:#x}");
            }
        }
    }

    #[test]
    fn an_exception_that_trapped_is_not_counted() {
        let mut cpu = Cpu::RESET;
        let plan = Plan::new(Features::default());
        let mut frame = Frame::RESET;
        frame.mxcsr = mxcsr(0, 0) | 1 << 0 | 1 << 5;
        Moves::of(&cache::Homes::of(&plan.map)).store(&mut cpu, &mut frame, FlagsAt::Saved);
        assert_eq!(cpu.fpsr, 1 << 4);
    }

    #[test]
    fn flags_go_where_the_row_says() {
        let mut frame = Frame::RESET;
        frame.eflags |= 1 << 0 | 1 << 11;
        let mut cpu = Cpu::RESET;
        cpu.flags = Flags::from_arm(0b0110 << 28);
        assert!(load_flags(&mut frame, &cpu, FlagsAt::Borrow));
        let borrow = Frame::RESET.eflags | 1 << 6;
        assert_eq!(frame.eflags, borrow);
        cpu.flags = Flags::CLEAR;
        assert!(load_flags(&mut frame, &cpu, FlagsAt::Saved));
        assert_eq!(frame.eflags, borrow, "a unit may still read them");
        assert!(!load_flags(
            &mut frame,
            &cpu,
            FlagsAt::SavedAnd(HostFlags(1))
        ));
    }

    #[test]
    fn flags_come_from_where_the_row_says() {
        let plan = Plan::new(Features::default());
        let mut cpu = Cpu::RESET;
        let mut frame = Frame::RESET;
        frame.eflags |= 1 << 6;
        Moves::of(&cache::Homes::of(&plan.map)).store(&mut cpu, &mut frame, FlagsAt::Saved);
        assert_eq!(to_arm(FlagsAt::Saved, cpu.flags, 0), 0);
        Moves::of(&cache::Homes::of(&plan.map)).store(&mut cpu, &mut frame, FlagsAt::Borrow);
        assert_eq!(to_arm(FlagsAt::Saved, cpu.flags, 0), 0b0110 << 28);
    }

    #[test]
    fn flags_that_a_row_can_not_have_keep_a_vcpu_out_of_it() {
        let compared = FlagsAt::FpCompare { swapped: false };
        let plan = cache::Homes::of(&Plan::new(Features::default()).map);
        // N alone is less, Z and C equal, C greater, and C and V unordered.
        for (nzcv, [logic, compare]) in [
            (0b0000, [true, false]),
            (0b0100, [true, false]),
            (0b1000, [true, true]),
            (0b0110, [false, true]),
            (0b0010, [false, true]),
            (0b0011, [false, true]),
            (0b1111, [false, false]),
        ] {
            let mut cpu = Cpu::RESET;
            cpu.flags = Flags::from_arm(nzcv << 28);
            for at in [FlagsAt::Saved, FlagsAt::Borrow, FlagsAt::Carry] {
                assert!(has_flags(&cpu, at), "{nzcv:04b} as {at:?}");
            }
            assert_eq!(has_flags(&cpu, FlagsAt::Logic), logic, "{nzcv:04b}");
            assert_eq!(has_flags(&cpu, compared), compare, "{nzcv:04b}");
            assert!(!has_flags(&cpu, FlagsAt::SavedAnd(HostFlags(1))));
            for (flags, are_there) in [(FlagsAt::Logic, logic), (compared, compare)] {
                let general = [Homes::NONE; 16];
                let low = [0; 2];
                let homes = Homes {
                    general,
                    flags,
                    low,
                };
                let nobody_asks = || unreachable!("a unit that counts on none asks for them");
                assert_eq!(homes.may_go_on(&cpu, &plan, nobody_asks), are_there);
            }
        }
    }

    #[test]
    fn bits_that_a_unit_takes_for_zero_keep_a_vcpu_out_if_they_are_not() {
        for plan in plans() {
            let plan = cache::Homes::of(&plan.map);
            let [_, homes] = plan.halves();
            for arm in 0..32 {
                for (value, zero) in [
                    ([u32::MAX.into(), 0], [true, true]),
                    ([1 << 32, 0], [false, true]),
                    ([0, 1], [false, false]),
                    ([0, 1 << 63], [false, false]),
                ] {
                    // All others are full, and nobody asks for them.
                    let mut cpu = Cpu::RESET;
                    cpu.v = [[u64::MAX; 2]; 32];
                    cpu.v[arm] = value;
                    let mut host = [[u64::MAX; 2]; 32];
                    let (mut stale, home) = (cpu.clone(), homes[arm]);
                    if home != cache::Homes::SLOT {
                        host[usize::from(home)] = value;
                        stale.v[arm] = [u64::MAX; 2];
                    }
                    for (from, zero) in zero.into_iter().enumerate() {
                        let mut low = [0; 2];
                        low[from] = 1 << arm;
                        let flags = FlagsAt::Saved;
                        assert_eq!(may_go_on(&cpu, flags, low), zero, "{arm} {value:x?} {from}");
                        let homes = Homes {
                            general: [Homes::NONE; 16],
                            flags,
                            low,
                        };
                        assert_eq!(
                            homes.may_go_on(&stale, &plan, || host),
                            zero,
                            "{arm} {from}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn an_address_in_the_monitors_part_keeps_a_vcpu_of_a_wide_machine_out() {
        let [users, kernels] = [300 << 39, 0xffff << 48 | 298 << 39];
        for (el1, inside, others) in [(false, users, kernels), (true, kernels, users)] {
            for n in 0..32 {
                let mut cpu = Cpu::RESET;
                for (va, may) in [
                    (inside, false),
                    (inside + (1 << 39) - 1, false),
                    (inside - 1, true),
                    (inside + (2 << 39), true),
                    (others, true),
                ] {
                    *cpu.x.get_mut(n).unwrap_or(&mut cpu.sp) = va;
                    assert_eq!(have_been_asked(&cpu, el1), may, "{n} {va:#x}");
                }
            }
        }
    }
}
