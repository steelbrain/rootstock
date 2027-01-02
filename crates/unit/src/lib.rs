//! A unit: a piece of translated code as the translator writes it, the cache places it and the
//! monitor reads it back (docs/interfaces.md, section 5).
//!
//! Nothing in a unit depends on where it will run but through a [`Reloc`] or an [`Exit`], so the same
//! bytes serve every address, every process and the file.
#![no_std]
extern crate alloc;

mod hints;
pub mod notes;

use alloc::vec::Vec;
use core::ops::{Range, RangeInclusive};

pub use hints::{AWAY, Hints, NoPeek, Peek};

/// What a translation depends on beyond the bytes it was made from. A new dependency is a new bit
/// here, never an assumption. PAN is none: the CPU checks it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct Ctx(pub u32);

impl Ctx {
    /// The code runs at EL1, in ring 0.
    pub const EL1: Ctx = Ctx(1 << 0);
    /// Floating point and NEON trap.
    pub const FP_TRAPPED: Ctx = Ctx(1 << 1);
    /// Data addresses of the low half carry a tag in their top byte.
    pub const TBI: Ctx = Ctx(1 << 2);
    /// One ARM instruction, then an exception.
    pub const SINGLE_STEP: Ctx = Ctx(1 << 3);
    /// FPCR.FZ: denormal numbers are taken for zero.
    pub const FP_FLUSH: Ctx = Ctx(1 << 4);
    /// FPCR.DN: a NaN that comes out is always the same one.
    pub const FP_ONE_NAN: Ctx = Ctx(1 << 5);
    /// FPCR.FZ16 or FPCR.AHP: numbers of 16 bits are not as the CPU has them.
    pub const FP_HALF: Ctx = Ctx(1 << 6);
    /// SCTLR_EL1.WXN: a page that can be written is not executed. No unit differs by it, but which ones may
    /// be entered does.
    pub const WXN: Ctx = Ctx(1 << 7);
    /// The vCPU has breakpoints or watchpoints in its registers. The units differ in where they end.
    pub const POINTS: Ctx = Ctx(1 << 11);

    /// Whether every bit of `bits` is set.
    #[must_use]
    pub const fn has(self, bits: Ctx) -> bool {
        self.0 & bits.0 == bits.0
    }

    /// Both sets of bits.
    #[must_use]
    pub const fn with(self, bits: Ctx) -> Ctx {
        Ctx(self.0 | bits.0)
    }
}

/// A name for an address space: an ASID with the tables of one low half, or one of the two that are always there. What a vCPU has found
/// there is kept under it. What code is, does not depend on it.
///
/// Two vCPUs may use one ASID for different tables at the same time (without `TTBR.CnP`), and macOS does,
/// as it has fewer ASIDs than programs. So the ASID alone does not say what is at an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct SpaceId(pub u32);

impl SpaceId {
    /// That of EL1, whichever program's tables it uses.
    pub const GLOBAL: SpaceId = SpaceId(u32::MAX);
    /// Every program's at once: for what EL0 finds by global mappings alone, which an ARM CPU's TLB has for all of them too.
    pub const COMMON: SpaceId = SpaceId(u32::MAX - 1);
    /// An ASID's spaces are next to each other.
    const ASID: u32 = u8::BITS;

    /// That of an ASID with one of the tables it is used for, which has this number among them.
    #[must_use]
    pub const fn own(asid: u16, number: u8) -> SpaceId {
        SpaceId((asid as u32) << SpaceId::ASID | number as u32)
    }

    /// Whether what is found there is good for whatever a vCPU uses.
    #[must_use]
    pub const fn is_always(self) -> bool {
        self.0 >= SpaceId::COMMON.0
    }

    /// The ASID of one that is a program's.
    #[must_use]
    pub const fn asid(self) -> u16 {
        (self.0 >> SpaceId::ASID) as u16
    }

    /// All that an ASID can have.
    #[must_use]
    pub const fn all_of(asid: u16) -> RangeInclusive<SpaceId> {
        SpaceId::own(asid, 0)..=SpaceId::own(asid, u8::MAX)
    }
}

/// Which x86 flags of EFLAGS hold ARM flags; the rest are in the saved form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct HostFlags(pub u8);

/// Where NZCV is at some point of a unit. `state` turns it into ARM's form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FlagsAt {
    /// In `Cpu.flags`.
    Saved,
    /// In EFLAGS as `cmp` leaves them: CF is the inverse of C.
    Borrow,
    /// In EFLAGS as `add` leaves them.
    Carry,
    /// N and Z in EFLAGS; C and V are 0.
    Logic,
    /// In EFLAGS as `ucomisd` leaves them.
    FpCompare {
        /// The operands were exchanged.
        swapped: bool,
    },
    /// In `Cpu.flags`, and these in EFLAGS as well.
    SavedAnd(HostFlags),
    /// Nowhere: they are what this makes of two values, which [`RegisterMap::made`] has. `wide`: of all 64 bits.
    Of { how: How, wide: bool },
    /// Nowhere: the same, and what the CCMP and CCMN behind that make of it. The operands of each follow in [`RegisterMap::made`].
    Chain {
        first: Compared,
        then: [Option<Then>; 2],
    },
    /// Nowhere: their saved form is what [`RegisterMap::made`] has in place of the first operand.
    Word,
}

impl FlagsAt {
    /// Which of these it is, counted from 0 in their order. No `match`: in the monitor one is a chain of branches.
    #[must_use]
    pub const fn number(&self) -> u8 {
        // SAFETY: an enum of this representation begins with its number in a byte.
        unsafe { *core::ptr::from_ref(self).cast::<u8>() }
    }
}

/// A comparison but for its operands. `wide`: of all 64 bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compared {
    pub how: How,
    pub wide: bool,
}

/// CCMP or CCMN: a comparison if a condition holds, and else these flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Then {
    /// By its number in ARM's instructions.
    pub cond: u8,
    pub nzcv: u8,
    pub compared: Compared,
}

/// What sets the flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum How {
    /// SUBS.
    Sub,
    /// ADDS.
    Add,
    /// ANDS.
    And,
}

/// Where an ARM register is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Home {
    /// In the host register with this number.
    Reg(u8),
    /// In its place in `Cpu`.
    Slot,
    /// Nowhere: it is the smallest of the 16 bytes in the vector register of the host with this number, and
    /// zeros above that. Whoever takes the registers from a stop works it out. A vCPU goes on in a row that
    /// says so only with the host's registers as they were.
    Smallest(u8),
    /// Nowhere: [`RegisterMap::made`] says how to work it out.
    Made,
}

/// How the value of an ARM register is worked out that is nowhere, in a [region](Unit::is_region).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Made {
    /// What this host register has, plus a number.
    Sum { reg: u8, add: i32 },
    /// What its place in `Cpu` has, plus a number. As the result goes to that place, it is worked out once at a stop. An operand of
    /// NZCV has no place.
    Added(i32),
    /// What this word of `Cpu::scratch` has, plus a number.
    Kept { word: u8, add: i32 },
    /// What this ARM register has once all of them are worked out, plus a number. For an operand of NZCV alone.
    Register { arm: u8, add: i32 },
    /// This number.
    Value(i64),
    /// An ARM address so many bytes from the unit's first word.
    Pc(i32),
}

/// Where every ARM register is at some point of a unit.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RegisterMap {
    /// X0 to X30, then SP.
    pub x: [Home; 32],
    /// V0 to V31.
    pub v: [Home; 32],
    /// Those that are [`Home::Made`], by their numbers, and then from 32 on for the operands of [`FlagsAt::Of`],
    /// [`FlagsAt::Chain`] and [`FlagsAt::Word`], of which there are [`RegisterMap::OPERANDS`] at most.
    pub made: Vec<(u8, Made)>,
}

impl RegisterMap {
    /// Those of three comparisons.
    pub const OPERANDS: usize = 6;
}

/// A row's register map: [`MapId::PLAN`], or an index into [`Unit::maps`] plus one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct MapId(pub u16);

impl MapId {
    /// Every register is where the machine's plan puts it.
    pub const PLAN: MapId = MapId(0);

    /// The index into [`Unit::maps`], or `None` for the plan.
    #[must_use]
    pub const fn index(self) -> Option<usize> {
        (self.0 as usize).checked_sub(1)
    }
}

/// The host code of one ARM instruction, or of a group fused into one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    /// Its first byte. It ends where the next row starts.
    pub host: u32,
    /// The word it was made from, counted from the request's first.
    pub word: u32,
    /// How many ARM instructions it is; `u8::MAX` for that many and more.
    pub len: u8,
    /// Where NZCV is at its start.
    pub flags: FlagsAt,
    /// Where the registers are at its start.
    pub map: MapId,
    /// From this byte of the row on, the instruction must not be started again.
    pub commit: u16,
    /// A vCPU may go on at its start whatever it did before, with the registers and flags where the row has them: the code
    /// from here on counts on nothing else.
    pub enter: bool,
}

/// The row that holds the host offset `host`, in a table sorted by host offset.
#[must_use]
pub fn locate(side: &[Row], host: u32) -> Option<&Row> {
    side.get(
        side.partition_point(|row| row.host <= host)
            .checked_sub(1)?,
    )
}

/// Where a unit can be entered: registers in the plan, flags saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryPoint {
    /// The ARM word, counted from the request's first.
    pub word: u32,
    /// Its host code.
    pub host: u32,
}

/// How far into a cache line of 64 bytes a unit's code begins, where units have gates. A translator may count on it for speed alone.
pub const BEGINS_AT: u32 = 16;

/// A direct branch that leaves the unit: a `jmp`, a `call` or a conditional jump with a displacement of 4 bytes,
/// which the cache writes while other CPUs may be running it. So the displacement, at `host + 1`, is 4-aligned.
///
/// The code it goes to is entered in the plan with the flags saved, so a branch where something is to be done on
/// the way goes to a `jmp` behind that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exit {
    /// The last byte of the opcode.
    pub host: u32,
    /// The ARM address it goes to, in bytes from the request's first word.
    pub target: i64,
    /// A second version of the code is to be entered there ([`Hints::splits`]): where the units of a page are joined for the file, this
    /// stays an exit, though the quick code for that address lies in the same unit then.
    pub stays: bool,
}

/// Where translated code asks the runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stub {
    /// `rax` is an ARM address: find or make its code, and go there.
    Lookup,
    /// The same where a gate was shut: the vCPU may not run the code that the lookup tables have for the address, which
    /// is its region's.
    Walk,
    /// `rax` is the number of an exit that is not linked yet.
    Link,
    /// The branch at a [`Reloc::Site`] calls it, with the ARM address that it goes to in `rax`: find or make its code, and go there.
    /// The cache may remember it for the next time.
    Site,
    Svc,
    Hvc,
    Brk,
    Undefined,
    Eret,
    /// An instruction that needs floating point or NEON, in a unit where they trap.
    FloatTrapped,
    /// A system register that is not a plain field of `Vcpu`.
    SysRead,
    SysWrite,
    /// The same for a register of the interrupt controller that handlers of interrupts use, whose number, bits 20 to 5 of the word,
    /// is in `ecx`. The host may do it at once, and return.
    Quick,
    Tlbi,
    Ic,
    Dc,
    At,
    /// Where queued maintenance must be finished.
    DsbIsh,
    Wfi,
    Wfe,
    Sev,
    Yield,
    /// `rax` is the ARM address that a branch goes to, by a pointer that led elsewhere when the unit was made, with 0 in `rdx`. Or it
    /// couldn't be read then: `rdx` is one more than the word that the unit is to be made from again.
    Moved,
    /// Only has the host follow the page tables, if a unit has written another register of them (`Private::switched`). The
    /// instruction that found out begins again, or does without.
    Tables,
    /// A rare operation without a memory access. 0: all that the instruction does.
    Op(u16),
    /// A rare form of a memory access.
    Mem(u16),
}

/// What `ecx` has at [`Stub::Quick`] beside the operation, for a `TLBI`: bits 20 and 19 of its word, in which each register has more.
pub const QUICK_SYS: u16 = 1 << 14;

impl Stub {
    /// Whether the unit calls it, as a host may return from it by itself. The others have the address behind a call as well, but
    /// jump to the stub.
    #[must_use]
    pub const fn is_called(self) -> bool {
        matches!(self, Stub::Tables | Stub::Quick)
    }

    /// Where the unit goes on once the runtime has done what it asks for, counted from the address that it left there: behind the
    /// `jmp`, if it has one. `None`: it doesn't.
    #[must_use]
    pub const fn behind(self) -> Option<u64> {
        match self {
            Stub::SysRead | Stub::SysWrite | Stub::Op(_) | Stub::Mem(_) => Some(5),
            Stub::Quick => Some(0),
            _ => None,
        }
    }
}

/// A place in the code that depends on where the unit runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reloc {
    /// 8 bytes at `at`: the ARM address of the request's first word, plus `add`.
    GuestPc { at: u32, add: i64 },
    /// A 4-byte displacement at `at`, counted from its end, to a stub.
    Stub { at: u32, id: Stub },
    /// The same, to a known function of the runtime.
    Known { at: u32, id: u32 },
    /// An aligned displacement at `at` of a jump or a call to where the unit goes on to [`Stub::Lookup`], with the ARM address in
    /// `rax`. The cache may have it lead elsewhere first: to a comparison with an address that it goes to often. Every register but `rax` and `rcx`
    /// and the flags are as at an [`Exit`].
    Site { at: u32 },
}

/// Some of the words of a page of 16 KiB.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Words(pub [u64; Words::MOST / 64]);

impl Words {
    /// How many the page has.
    pub const MOST: usize = 4096;
    pub const NONE: Words = Words([0; Words::MOST / 64]);
    pub const ALL: Words = Words([!0; Words::MOST / 64]);

    #[must_use]
    pub fn has(&self, word: u32) -> bool {
        let words = self.0.get(word as usize / 64);
        words.is_some_and(|words| words >> (word % 64) & 1 != 0)
    }

    /// Adds a word, if the page has it.
    pub fn add(&mut self, word: u32) {
        if let Some(words) = self.0.get_mut(word as usize / 64) {
            *words |= 1 << (word % 64);
        }
    }

    pub fn remove(&mut self, word: u32) {
        if let Some(words) = self.0.get_mut(word as usize / 64) {
            *words &= !(1 << (word % 64));
        }
    }

    /// Adds all words of the page in front of this one.
    pub fn add_all_before(&mut self, word: u32) {
        for (at, words) in (0..).step_by(64).zip(&mut self.0) {
            let before = word.saturating_sub(at);
            *words |= if before < 64 { (1 << before) - 1 } else { !0 };
        }
    }
}

/// A piece of translated code.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unit {
    /// The host code.
    pub code: Vec<u8>,
    /// The words it was made from, sorted: what must not change.
    pub used: Vec<Range<u32>>,
    /// Sorted by word.
    pub entries: Vec<EntryPoint>,
    /// Sorted by host offset.
    pub side: Vec<Row>,
    /// The register maps the rows name, beside the plan.
    pub maps: Vec<RegisterMap>,
    pub exits: Vec<Exit>,
    pub relocs: Vec<Reloc>,
    /// It is a second version of code that runs often (docs/interfaces.md, section 7). While the vCPU is in it, the ARM registers'
    /// places in `Cpu` may hold anything: only a row's map says where they are. So whoever takes them from there and stores
    /// them goes on in other code. All rows have a map of the unit's own, and none is to `enter`.
    pub is_region: bool,
    /// What a vCPU must have where it goes on at a row that it may [enter](Row::enter), sorted by the first rows. The code knows it from
    /// all the ways to where a loop begins, or from an instruction before.
    pub low: Vec<Low>,
}

/// Zeros in a vector register that the code counts on if a vCPU goes on at one of some rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Low {
    /// Where the first of these rows begins, and the last.
    pub first: u32,
    pub last: u32,
    pub register: u8,
    /// Its bits are zero from 64 on. Else from 32 on.
    pub from_64: bool,
}

/// What is wrong with a unit. One read from a file may be anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Malformed {
    /// No code, or 2 GiB of it or more.
    Code,
    /// The words are not sorted, or a range is empty.
    Used,
    /// There is no entry, or one is out of order, outside the code or of a word not used.
    Entries,
    /// A row is out of order, outside the code, of a word not used, or names no map.
    Side,
    /// An exit is outside the code, misaligned, or not a branch by 4 bytes.
    Exits,
    /// A relocation is outside the code, or a region's to a stub that it [goes on behind](Stub::behind).
    Relocs,
}

/// The first byte of `jmp rel32`.
pub const JMP: u8 = 0xe9;
/// The first byte of `call rel32`.
pub const CALL: u8 = 0xe8;
/// A call of what is right behind it, and the first byte of that: a jump, to a stub that takes the word off the return stack.
pub const CALL_NEXT: [u8; 6] = [CALL, 0, 0, 0, 0, JMP];
/// The first byte of a conditional jump by 4 bytes. The second one is `0x80` with the condition.
pub const JCC: u8 = 0x0f;

impl Unit {
    /// Checks everything that placing and reading the unit rely on. It says nothing about whether the
    /// code is right.
    pub fn check(&self) -> Result<(), Malformed> {
        let len = u32::try_from(self.code.len()).map_err(|_| Malformed::Code)?;
        require(len > 0 && len <= i32::MAX as u32, Malformed::Code)?;
        let inside = |at: u32, size: u32| at.checked_add(size).is_some_and(|end| end <= len);

        require(
            self.used.iter().all(|range| range.start < range.end),
            Malformed::Used,
        )?;
        require(
            self.used.is_sorted_by(|a, b| a.end <= b.start),
            Malformed::Used,
        )?;

        require(!self.entries.is_empty(), Malformed::Entries)?;
        require(
            self.entries.is_sorted_by(|a, b| a.word < b.word),
            Malformed::Entries,
        )?;
        let good = |entry: &EntryPoint| inside(entry.host, 1) && self.uses(entry.word);
        require(self.entries.iter().all(good), Malformed::Entries)?;

        // Nearly every row's word is in the range of the one before.
        let mut range = 0..0;
        // Where the next row may be.
        let mut next = 0;
        let mut are_good = true;
        for row in &self.side {
            if !range.contains(&row.word) {
                range = self.range_of(row.word).unwrap_or(0..0);
            }
            let has_map = row.map.index().is_none_or(|index| index < self.maps.len());
            are_good &= (row.host >= next) & range.contains(&row.word) & has_map;
            next = row.host.saturating_add(1);
        }
        require(are_good && next <= len, Malformed::Side)?;
        let good = |low: &Low| low.first <= low.last && low.last <= len && low.register < 32;
        let sorted = self.low.is_sorted_by_key(|low| low.first);
        require(sorted && self.low.iter().all(good), Malformed::Side)?;

        let good = |exit: &Exit| {
            inside(exit.host, 5) && exit.host % 4 == 3 && self.branches_at(exit.host as usize)
        };
        require(self.exits.iter().all(good), Malformed::Exits)?;

        let good = |reloc: &Reloc| match *reloc {
            Reloc::GuestPc { at, .. } => inside(at, 8),
            Reloc::Stub { at, .. } | Reloc::Known { at, .. } => inside(at, 4),
            Reloc::Site { at } => at % 4 == 0 && inside(at, 4),
        };
        require(self.relocs.iter().all(good), Malformed::Relocs)?;
        let starts_again = |reloc: &Reloc| match *reloc {
            Reloc::Stub { at, .. } => at
                .checked_sub(1)
                .is_some_and(|jump| self.starts_again_at(jump)),
            _ => false,
        };
        require(!self.relocs.iter().any(starts_again), Malformed::Side)
    }

    /// Whether an instruction is started again that is interrupted at the jump at `host`, behind a call of that jump. The stub that it
    /// leads to takes the word off the return stack, and what is started again leaves it there: one place off, each return from then
    /// on compares the ARM address with a word that isn't one.
    fn starts_again_at(&self, host: u32) -> bool {
        self.code[..=host as usize].ends_with(&CALL_NEXT)
            && locate(&self.side, host).is_some_and(|row| host - row.host < row.commit.into())
    }

    /// Whether the last byte of an exit's opcode is at `host`.
    fn branches_at(&self, host: usize) -> bool {
        match self.code[host] {
            JMP | CALL => true,
            0x80..=0x8f => host > 0 && self.code[host - 1] == JCC,
            _ => false,
        }
    }

    /// Whether the unit was made from `word`.
    #[must_use]
    pub fn uses(&self, word: u32) -> bool {
        self.range_of(word).is_some()
    }

    /// The range of `used` that has `word`.
    fn range_of(&self, word: u32) -> Option<Range<u32>> {
        let next = self.used.partition_point(|range| range.end <= word);
        let range = self.used.get(next)?;
        range.contains(&word).then(|| range.clone())
    }
}

fn require(holds: bool, or: Malformed) -> Result<(), Malformed> {
    if holds { Ok(()) } else { Err(or) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn each_table_of_an_asid_has_a_space_of_its_own_beside_the_others() {
        let own = SpaceId::own(5, 2);
        assert_ne!(own, SpaceId::own(5, 1));
        assert!(SpaceId::all_of(5).contains(&own) && !SpaceId::all_of(4).contains(&own));
        assert_eq!(own.asid(), 5);
        assert!(SpaceId::own(u16::MAX, u8::MAX) < SpaceId::GLOBAL);
    }

    #[test]
    fn words_in_front_of_one_are_added_and_no_other() {
        for word in [0, 1, 63, 64, 65, 4095, 4096] {
            let mut words = Words::NONE;
            words.add_all_before(word);
            assert!((0..4096).all(|at| words.has(at) == (at < word)), "{word}");
            words.remove(63);
            assert!(!words.has(63) && (word < 2 || words.has(0)), "{word}");
        }
    }

    fn row(host: u32, word: u32) -> Row {
        Row {
            host,
            word,
            len: 1,
            flags: FlagsAt::Saved,
            map: MapId::PLAN,
            commit: 0,
            enter: false,
        }
    }

    fn good() -> Unit {
        Unit {
            code: vec![0x90, 0x90, 0x90, JMP, 0, 0, 0, 0],
            used: vec![2..4, 6..7],
            entries: vec![EntryPoint { word: 2, host: 0 }],
            side: vec![row(0, 2), row(2, 3), row(3, 6)],
            exits: vec![Exit {
                host: 3,
                target: -8,
                stays: false,
            }],
            ..Unit::default()
        }
    }

    #[test]
    fn an_instruction_with_a_word_on_the_return_stack_is_not_started_again() {
        // `call` of what follows, and `jmp` to a stub, in a row that begins with it and has this `commit`.
        let of = |commit| Unit {
            code: vec![0x90, CALL, 0, 0, 0, 0, JMP, 0, 0, 0, 0],
            used: vec![0..1, 2..3],
            entries: vec![EntryPoint { word: 0, host: 0 }],
            side: vec![Row {
                commit,
                ..row(1, 0)
            }],
            relocs: vec![Reloc::Stub {
                at: 7,
                id: Stub::DsbIsh,
            }],
            ..Unit::default()
        };
        for (commit, checked) in [
            (0, Ok(())),
            (5, Ok(())),
            (6, Err(Malformed::Side)),
            (u16::MAX, Err(Malformed::Side)),
        ] {
            assert_eq!(of(commit).check(), checked, "{commit}");
        }
    }

    #[test]
    fn an_offset_belongs_to_the_row_it_is_in() {
        let side = [row(4, 0), row(9, 1)];
        assert_eq!(locate(&side, 3), None);
        assert_eq!(locate(&side, 4).unwrap().word, 0);
        assert_eq!(locate(&side, 8).unwrap().word, 0);
        assert_eq!(locate(&side, 9).unwrap().word, 1);
        assert_eq!(locate(&side, 900).unwrap().word, 1);
    }

    #[test]
    fn only_the_words_in_its_ranges_are_used() {
        let used: Vec<u32> = (0..10).filter(|&word| good().uses(word)).collect();
        assert_eq!(used, [2, 3, 6]);
    }

    #[test]
    fn an_exit_is_a_jump_a_call_or_a_conditional_jump() {
        for (opcode, checked) in [
            ([0x90, JMP], Ok(())),
            ([0x90, CALL], Ok(())),
            ([JCC, 0x84], Ok(())),
            ([0x90, 0x84], Err(Malformed::Exits)),
            ([JCC, 0x90], Err(Malformed::Exits)),
        ] {
            let mut unit = good();
            unit.code[2..4].copy_from_slice(&opcode);
            assert_eq!(unit.check(), checked, "{opcode:x?}");
        }
    }

    #[test]
    fn a_unit_that_would_break_its_reader_is_refused() {
        type Damage = fn(&mut Unit);
        let cases: &[(Damage, Malformed)] = &[
            (|u| u.code.clear(), Malformed::Code),
            (|u| u.used[1] = 3..5, Malformed::Used),
            (|u| u.used[0] = 3..3, Malformed::Used),
            (|u| u.entries.clear(), Malformed::Entries),
            (|u| u.entries[0].host = 8, Malformed::Entries),
            (|u| u.entries[0].word = 5, Malformed::Entries),
            (|u| u.side[1].host = 0, Malformed::Side),
            (|u| u.side[1].word = 4, Malformed::Side),
            (|u| u.side[1].map = MapId(1), Malformed::Side),
            (|u| u.exits[0].host = 4, Malformed::Exits),
            (|u| u.exits[0].host = u32::MAX, Malformed::Exits),
            (|u| u.code[3] = 0x90, Malformed::Exits),
            (
                |u| u.relocs.push(Reloc::GuestPc { at: 1, add: 0 }),
                Malformed::Relocs,
            ),
            (
                |u| {
                    u.relocs.push(Reloc::Known {
                        at: u32::MAX,
                        id: 0,
                    })
                },
                Malformed::Relocs,
            ),
        ];
        assert_eq!(good().check(), Ok(()));
        for (at, (damage, error)) in cases.iter().enumerate() {
            let mut unit = good();
            damage(&mut unit);
            assert_eq!(unit.check(), Err(*error), "case {at}");
        }
    }
}
