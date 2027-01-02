//! What becomes of each word.
//!
//! What is [`Fate::Same`] is said here by name, instruction by instruction, and the rest is
//! [`Fate::Trap`]: a word that nobody thought of never runs by accident.

use a64::{
    Addr, Auth, BarrierOp, BranchOp, Crypto3Op, Crypto4Op, ExcOp, Fill, FlagOp, Inst, Lanes, Mask,
    Need, Order, Reg, Size, SysOp, SysReg, V3Op, Wb, decode,
};

use crate::asm;
use crate::bodies::{self, Atomic, Swap};
use crate::kernel::{self, Kernel};
use crate::stub::Stub;

/// What becomes of a word in the copy that runs.
#[derive(Clone, Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "a fate is looked at once and thrown away, and nothing here can allocate"
)]
pub enum Fate {
    /// It stays: this CPU does what the guest's would.
    Same,
    /// Another word does the same.
    Word(u32),
    /// A branch to a stub.
    Stub(Stub),
    /// An undefined word: it is done by other means, or is undefined for the guest too.
    Trap,
}

/// What of the guest the fate of a word depends on.
#[derive(Clone, Copy, Debug)]
pub struct Guest {
    pub thread: Thread,
    /// Whether pointers to code have a tag in their top byte, which XPACI then leaves alone.
    pub code_tags: Tags,
    /// The same for pointers to data, and XPACD.
    pub data_tags: Tags,
    /// Whether the CPU's FPCR is the guest's, so that it can be read there. It is not once the guest has set a bit for
    /// half precision, which an ARMv8.0 CPU doesn't have.
    pub same_fpcr: bool,
    /// Whether `CLREX` has to trap: an exclusive load was done by hand, whose reservation the CPU knows nothing of.
    pub sees_clrex: bool,
    /// Whether both halves of the addresses have at most 47 bits, so that a load can have a stub that
    /// goes [through the other view](crate::OTHER).
    pub has_other_view: bool,
    /// Whether the guest is told that STP of two X registers stores 16 aligned bytes in one step (FEAT_LSE2). A CPU without it
    /// stores two times 8. It loads all 16 at once if they were stored so: that is known of a Cortex-A72 alone, by measurement.
    pub whole_stores: bool,
    /// For code of EL1: what it has beyond a program.
    pub kernel: Option<Kernel>,
}

/// Which half of the addresses has tags: TBI0 and TBI1 of TCR_EL1, with TBID for code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tags {
    pub low: bool,
    pub high: bool,
}

/// Where the guest's TPIDR_EL0 is, as stubs use the CPU's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thread {
    /// In the save area, at [`save::THREAD`](crate::save::THREAD).
    Memory,
    /// In the CPU's TPIDRRO_EL0, which only EL1 can write.
    ReadOnly,
}

/// Whether the word number `at` of these, an XPAC, only serves to find out if an AUT has failed: `AUT a`, `MOV b, a`,
/// `XPAC b`, `CMP a, b`, as compilers write it for CPUs whose AUT gives a wrong pointer instead of an exception. No AUT
/// fails here, so a `NOP` in its place lets the comparison find what it should.
///
/// `words` are those of a page. It is not taken for such a check if a branch among them goes into the middle of it, or if
/// it is not on the page as a whole.
#[must_use]
pub fn is_check(words: &[u32], at: usize) -> bool {
    let Some(&[check, copy, strip, compare]) = at
        .checked_sub(2)
        .and_then(|first| words.get(first..)?.first_chunk())
    else {
        return false;
    };
    let (
        Inst::Pac {
            auth: true, rd: a, ..
        },
        Inst::Xpac { rd: b, .. },
    ) = (decode(check), decode(strip))
    else {
        return false;
    };
    let is_check = a != b
        && a.0 < 31
        && b.0 < 31
        && copy == asm::mov(true, b, a)
        && compare == asm::cmp(Size::D, false, a, b);
    let middle = at - 1..=at + 1;
    let into_it = |(n, &word): (usize, &u32)| {
        goes(word)
            .and_then(|by| n.checked_add_signed(by / 4))
            .is_some_and(|to| middle.contains(&to))
    };
    is_check && !words.iter().enumerate().any(into_it)
}

/// How far a branch goes whose word says that, in bytes.
fn goes(word: u32) -> Option<isize> {
    match decode(word) {
        Inst::B { off } | Inst::Bl { off } => Some(off as isize),
        Inst::BCond { off, .. } | Inst::Cbz { off, .. } | Inst::Tbz { off, .. } => {
            Some(off as isize)
        }
        _ => None,
    }
}

/// Whether the word is STP or STNP of two X registers. Those whose base is SP or the frame's X29 are not among them: see
/// docs/arm64-host/guest.md, section 4.
#[inline]
pub(crate) fn stores_16(word: u32) -> bool {
    let base = word >> 5 & 31;
    (word & 0xfe40_0000 == 0xa800_0000) & (base != 31) & (base != 29)
}

/// Whether this word can be run where it is: the CPU does it as the guest's would, or traps by itself, so that whoever
/// runs it learns of it. The CPU's EL1 has to keep EL0 from CTR_EL0 and DAIF.
///
/// A hot path as [`vet_page`] is.
#[inline]
#[must_use]
pub fn can_stay(word: u32, guest: &Guest) -> bool {
    !(may_pass(word) || guest.whole_stores && stores_16(word))
        || !passes(word, guest)
        || matches!(vet(word, guest), Fate::Same)
}

/// Whether the word is one of the few kinds that [`passes`] can be true of: system instructions, and the loads and
/// stores between LDUR and those with write-back, LDTR among them.
#[inline]
pub(crate) fn may_pass(word: u32) -> bool {
    word >> 24 == 0xd5 || word & 0x3b20_0c00 == 0x3800_0800
}

/// Whether the CPU would do this word of the guest's without a trap, and maybe otherwise.
pub(crate) fn passes(word: u32, guest: &Guest) -> bool {
    let as_program = |inst: Inst| inst.access().is_some_and(|access| access.user);
    match decode(word) {
        Inst::Mrs {
            reg: SysReg::DAIF | SysReg::CTR_EL0,
            ..
        }
        | Inst::Msr {
            reg: SysReg::DAIF, ..
        } => false,
        inst if is_clrex(&inst) => guest.sees_clrex,
        _ if guest.whole_stores && stores_16(word) => true,
        // As EL0 the CPU does LDTR with the rights of what runs.
        inst => silent(word) || guest.kernel.is_some() && as_program(inst),
    }
}

fn is_clrex(inst: &Inst) -> bool {
    matches!(
        inst,
        Inst::Barrier {
            op: BarrierOp::Clrex,
            ..
        }
    )
}

/// The most words that [`vet_page`] takes: those of 4 KiB.
pub const PAGE_WORDS: usize = 1024;

/// Calls `each` with the number and the fate of every word of a page that does not stay, in their order, until it says
/// false. A word that [only checks](is_check) an authentication is among them.
///
/// It is a hot path: a program's first run of each page waits for it. Few words need more than a look at a table, and
/// they are sorted out first, without a branch that the CPU could guess wrong.
///
/// # Panics
/// With more than [`PAGE_WORDS`].
pub fn vet_page(words: &[u32], guest: &Guest, mut each: impl FnMut(usize, Fate) -> bool) {
    let mut others = [0; PAGE_WORDS];
    let mut count = 0;
    for (n, &word) in (0..).zip(words) {
        others[count] = n;
        count += usize::from(!stays_by_table(word) | (guest.whole_stores & stores_16(word)));
    }
    for n in others[..count].iter().map(|&n: &u16| usize::from(n)) {
        let word = words[n];
        let fate = if stays_plainly(word) && !(guest.whole_stores && stores_16(word)) {
            continue;
        } else if word == asm::UDF {
            // What pages are filled up with.
            Fate::Trap
        } else {
            match vet(word, guest) {
                Fate::Same => continue,
                Fate::Stub(_) if is_check(words, n) => Fate::Word(asm::NOP),
                fate => fate,
            }
        };
        if !each(n, fate) {
            return;
        }
    }
}

/// Whether all words stay that have the upper 11 bits of this one, and stay the same for every guest.
#[inline]
pub(crate) fn stays_by_table(word: u32) -> bool {
    static TOPS: [u32; 64] = {
        let mut tops = [0; 64];
        let mut top = 0;
        while top < 2048 {
            tops[top / 32] |= (stays_by_its_top(top as u32) as u32) << (top % 32);
            top += 1;
        }
        tops
    };
    TOPS[(word >> 26) as usize] >> (word >> 21 & 31) & 1 != 0
}

/// The same for the most common words that need another look.
#[inline]
pub(crate) fn stays_plainly(word: u32) -> bool {
    /// What functions begin and end with.
    const PACIASP: u32 = 0xd503_233f;
    const AUTIASP: u32 = 0xd503_23bf;
    let has = |mask: u32, value: u32| word & mask == value;
    match word >> 24 & 0x1f {
        // B.cond
        0b1_0100 => has(0xff00_0010, 0x5400_0000),
        0b1_0101 => matches!(word, asm::NOP | PACIASP | AUTIASP),
        // BR, BLR, RET
        0b1_0110 => {
            has(0xffff_fc1f, 0xd61f_0000)
                || has(0xffff_fc1f, 0xd63f_0000)
                || has(0xffff_fc1f, 0xd65f_0000)
        }
        // AND, ORR, EOR, ANDS of 64 bits with one run of ones
        0b1_0010 => has(0x80c0_0000, 0x8040_0000) && !has(0xfc00, 0xfc00),
        // AND, ORR, EOR, ANDS and their like, then ADD, SUB, of 32 bits and registers, without a shift
        0b0_1010 => has(0x8000_fc00, 0),
        0b0_1011 => has(0x80e0_fc00, 0),
        // LDR, STR of a general register, up to 64 bits: LDUR, with write-back or a register, but not LDTR
        0b1_1000 => {
            has(0x3000_0000, 0x3000_0000)
                && !has(0x80c0_0000, 0x80c0_0000)
                && (has(0x0020_0c00, 0)
                    || has(0x0020_0400, 0x0000_0400)
                    || has(0x0020_4c00, 0x0020_4800))
        }
        // CSEL and its like
        0b1_1010 => has(0x3fe0_0800, 0x1a80_0000),
        _ => false,
    }
}

const fn stays_by_its_top(top: u32) -> bool {
    let word = top << 21;
    let has = [
        // B, BL, CBZ, CBNZ, TBZ, TBNZ
        word & 0x7c00_0000 == 0x1400_0000,
        word & 0x7c00_0000 == 0x3400_0000,
        // ADR, ADRP; ADD, SUB of an immediate
        word & 0x1f00_0000 == 0x1000_0000,
        word & 0x1f80_0000 == 0x1100_0000,
        // MOVZ, MOVN, MOVK
        word & 0x1f80_0000 == 0x1280_0000
            && word & 0x6000_0000 != 0x2000_0000
            && (word >> 31 == 1 || word & 0x0040_0000 == 0),
        // SBFM, BFM, UBFM of 64 bits
        word & 0x9fc0_0000 == 0x9340_0000 && word & 0x6000_0000 != 0x6000_0000,
        // AND, ORR, EOR, ANDS and their like, and ADD, SUB, of 64 bits and registers
        word & 0x9f00_0000 == 0x8a00_0000,
        word & 0x9f20_0000 == 0x8b00_0000 && word & 0x00c0_0000 != 0x00c0_0000,
        // LDP, STP of general registers
        word & 0x7e00_0000 == 0x2800_0000,
        // LDR, STR of a general register with an offset
        word & 0x3f00_0000 == 0x3900_0000 && word & 0x80c0_0000 != 0x80c0_0000,
    ];
    let mut n = 0;
    while n < has.len() {
        if has[n] {
            return true;
        }
        n += 1;
    }
    false
}

/// The fate of `word`, in a program or in a kernel.
#[must_use]
pub fn vet(word: u32, guest: &Guest) -> Fate {
    vet_among(word, guest, Mask::default())
}

/// The same for a stub that borrows none of these registers either.
pub(crate) fn vet_among(word: u32, guest: &Guest, others: Mask) -> Fate {
    let inst = decode(word);
    if let Some(kernel) = &guest.kernel
        && let Some(fate) = kernel::vet(word, &inst, kernel)
    {
        return fate;
    }
    if guest.sees_clrex && is_clrex(&inst) {
        return Fate::Trap;
    }
    if guest.whole_stores
        && stores_16(word)
        && let Inst::StorePair {
            rt,
            rt2,
            rn,
            wb,
            off,
            ..
        } = inst
    {
        let taken = inst.uses() | others;
        return Fate::Stub(bodies::whole_store(taken, word, [rt, rt2], (rn, wb, off)));
    }
    if stays(&inst, word) {
        return Fate::Same;
    }
    let taken = inst.uses() | inst.defs() | others;
    match inst {
        Inst::Pac { hint: false, .. } => Fate::Word(asm::NOP),
        Inst::Xpac { data, rd, .. } => {
            let tags = if data {
                guest.data_tags
            } else {
                guest.code_tags
            };
            if rd == Reg::ZR {
                Fate::Word(asm::NOP)
            } else {
                Fate::Stub(bodies::strip(rd, tags))
            }
        }
        Inst::Pacga { rd: Reg::ZR, .. } => Fate::Word(asm::NOP),
        Inst::Pacga { rd, rn, rm } => {
            // SP as a modifier has no place in the checksum's operands.
            if rm == Reg::SP {
                Fate::Trap
            } else {
                Fate::Stub(bodies::mix(taken, rd, rn, rm))
            }
        }
        Inst::BranchReg {
            op,
            rn,
            auth: Auth::With { .. },
        } => Fate::Word(asm::branch_register(op, rn)),
        Inst::LoadAuth {
            rt, rn, wb, off, ..
        } => load_auth(taken, rt, rn, wb, off),
        Inst::Load {
            size,
            fill,
            order: order @ (Order::Weak | Order::Region),
            rt,
            addr: Addr::Imm { rn, off, .. },
            ..
        } => {
            if fill == Fill::Zero && off == 0 {
                Fate::Word(asm::ordered(size, true, rt, rn))
            } else if order == Order::Weak {
                let opc = match fill {
                    Fill::Zero => 1,
                    Fill::Sign64 => 2,
                    Fill::Sign32 => 3,
                };
                let load = asm::unscaled(size, opc, 0, rt, rn, off);
                Fate::Stub(bodies::between(None, load, asm::DMB_ISHLD))
            } else {
                Fate::Trap
            }
        }
        Inst::Store {
            size,
            order: Order::Strong | Order::Region,
            rt,
            addr: Addr::Imm { rn, off, .. },
            ..
        } => {
            if off == 0 {
                Fate::Word(asm::ordered(size, false, rt, rn))
            } else {
                // The second barrier keeps a later LDAR behind it, as STLR would.
                let store = asm::unscaled(size, 0, 0, rt, rn, off);
                Fate::Stub(bodies::between(Some(asm::DMB_ISH), store, asm::DMB_ISH))
            }
        }
        Inst::Atomic {
            op,
            size,
            acquire,
            release,
            rs,
            rt,
            rn,
        } => Fate::Stub(bodies::atomic(
            taken,
            &Atomic {
                op,
                size,
                acquire,
                release,
                rs,
                rt,
                rn,
            },
        )),
        Inst::Cas {
            size,
            acquire,
            release,
            rs,
            rt,
            rn,
        } => Fate::Stub(bodies::compare_and_swap(
            taken,
            &Swap {
                size,
                acquire,
                release,
                rs,
                rt,
                rn,
            },
        )),
        Inst::CasPair {
            size,
            acquire,
            release,
            rs,
            rt,
            rn,
        } => Fate::Stub(bodies::compare_and_swap_pair(
            taken,
            &Swap {
                size,
                acquire,
                release,
                rs,
                rt,
                rn,
            },
        )),
        Inst::Barrier {
            op: BarrierOp::Sb, ..
        } => Fate::Stub(bodies::between(None, asm::DSB_NSH, asm::ISB)),
        Inst::Flag { op: FlagOp::Cfinv } => Fate::Stub(bodies::invert_carry()),
        Inst::V3 {
            op: op @ (V3Op::Sdot | V3Op::Udot),
            lanes,
            vd,
            vn,
            vm,
            ..
        } => Fate::Stub(bodies::dot(
            taken,
            op == V3Op::Sdot,
            lanes == Lanes::Full,
            vd,
            vn,
            vm,
            None,
        )),
        Inst::VElem {
            op: op @ (V3Op::Sdot | V3Op::Udot),
            lanes,
            vd,
            vn,
            vm,
            idx,
            ..
        } => Fate::Stub(bodies::dot(
            taken,
            op == V3Op::Sdot,
            lanes == Lanes::Full,
            vd,
            vn,
            vm,
            Some(idx),
        )),
        Inst::Mrs {
            rt,
            reg: SysReg::TPIDR_EL0,
        } => match guest.thread {
            Thread::ReadOnly => Fate::Word(asm::mrs(rt, SysReg::TPIDRRO_EL0)),
            Thread::Memory if rt == Reg::ZR => Fate::Word(asm::NOP),
            Thread::Memory => Fate::Stub(bodies::thread_read(rt)),
        },
        Inst::Msr {
            rt,
            reg: SysReg::TPIDR_EL0,
        } if guest.thread == Thread::Memory => Fate::Stub(bodies::thread_write(taken, rt)),
        Inst::Mrs {
            reg: SysReg::FPCR, ..
        } if guest.same_fpcr => Fate::Same,
        Inst::Crypto4 { op, vd, vn, vm, va } => match op {
            Crypto4Op::Eor3 => Fate::Stub(bodies::eor3(vd, [vn, vm, va])),
            Crypto4Op::Bcax => Fate::Stub(bodies::bcax(taken, vd, vn, vm, va)),
            Crypto4Op::Sm3ss1 => Fate::Trap,
        },
        Inst::Crypto3 {
            op: Crypto3Op::Rax1,
            vd,
            vn,
            vm,
        } => Fate::Stub(bodies::rax1(taken, vd, vn, vm)),
        Inst::Xar { vd, vn, vm, rotate } => Fate::Stub(bodies::xar(taken, vd, vn, vm, rotate)),
        _ => Fate::Trap,
    }
}

/// LDRAA and LDRAB: a load of 8 bytes, whose offset goes further down than that of any other.
fn load_auth(taken: Mask, rt: Reg, rn: Reg, wb: Wb, off: i32) -> Fate {
    let near = (-256..256).contains(&off);
    match wb {
        // The architecture lets this one do anything.
        Wb::Pre if rt == rn => Fate::Trap,
        Wb::Pre if near => Fate::Word(asm::unscaled(Size::D, 1, 3, rt, rn, off)),
        Wb::No if off >= 0 => Fate::Word(asm::x_at(true, rt, rn, off as u32)),
        Wb::No if near => Fate::Word(asm::unscaled(Size::D, 1, 0, rt, rn, off)),
        // One word can't have it, and 4096 is one more than one addition has.
        _ if off == -4096 => Fate::Trap,
        _ => Fate::Stub(bodies::far_load(taken, rt, rn, off, wb == Wb::Pre)),
    }
}

/// Whether this CPU does the instruction, and as the guest's would.
fn stays(inst: &Inst, word: u32) -> bool {
    if !matches!(inst.need(), Need::Base | Need::Crc32) {
        return false;
    }
    match *inst {
        // Without a signature there is nothing to do, and that is what these are here.
        Inst::Pac { hint, .. } => hint,
        Inst::Exc { op, .. } => matches!(op, ExcOp::Svc | ExcOp::Brk),
        Inst::Barrier { .. } | Inst::Hint { .. } => true,
        Inst::Mrs { reg, .. } | Inst::Msr { reg, .. } => HERE.contains(&reg),
        Inst::Sys { op, .. } => op == ZVA,
        // The two forms that `need` does not tell from an older one, by their bits: STLUR with an
        // offset of 0, and FMOV of a half-precision constant to a vector.
        Inst::Store { .. } => word & 0x3f20_0c00 != 0x1900_0000,
        Inst::VImm { .. } => word & 0xbff8_fc00 != 0x0f00_fc00,
        Inst::BranchReg { op, .. } => matches!(op, BranchOp::Br | BranchOp::Blr | BranchOp::Ret),

        Inst::Adr { .. }
        | Inst::Adrp { .. }
        | Inst::AddSubImm { .. }
        | Inst::AddSubReg { .. }
        | Inst::AddSubExt { .. }
        | Inst::AddSubCarry { .. }
        | Inst::LogicImm { .. }
        | Inst::LogicReg { .. }
        | Inst::MovWide { .. }
        | Inst::Bitfield { .. }
        | Inst::Extr { .. }
        | Inst::ShiftReg { .. }
        | Inst::Div { .. }
        | Inst::Crc32 { .. }
        | Inst::MulAdd { .. }
        | Inst::MulAddLong { .. }
        | Inst::MulHigh { .. }
        | Inst::Unary { .. }
        | Inst::CondSel { .. }
        | Inst::CondCmpReg { .. }
        | Inst::CondCmpImm { .. }
        | Inst::B { .. }
        | Inst::Bl { .. }
        | Inst::BCond { .. }
        | Inst::Cbz { .. }
        | Inst::Tbz { .. }
        | Inst::Load { .. }
        | Inst::LoadLit { .. }
        | Inst::LoadPair { .. }
        | Inst::StorePair { .. }
        | Inst::LoadEx { .. }
        | Inst::StoreEx { .. }
        | Inst::LoadExPair { .. }
        | Inst::StoreExPair { .. }
        | Inst::Prefetch { .. }
        | Inst::PrefetchLit { .. }
        | Inst::VLoad { .. }
        | Inst::VStore { .. }
        | Inst::VLoadLit { .. }
        | Inst::VLoadPair { .. }
        | Inst::VStorePair { .. }
        | Inst::VMulti { .. }
        | Inst::VLane { .. }
        | Inst::VLoadDup { .. }
        | Inst::FmovToGp { .. }
        | Inst::FmovFromGp { .. }
        | Inst::FpToInt { .. }
        | Inst::IntToFp { .. }
        | Inst::Fp1 { .. }
        | Inst::Fp2 { .. }
        | Inst::Fp3 { .. }
        | Inst::Fcvt { .. }
        | Inst::Fcmp { .. }
        | Inst::FcmpZero { .. }
        | Inst::Fccmp { .. }
        | Inst::Fcsel { .. }
        | Inst::FmovImm { .. } => true,
        _ => vector_stays(inst),
    }
}

/// The system registers that a program reads and writes here as there. FPCR is not one of them, as
/// it has no FZ16 here: see [`Guest::same_fpcr`].
const HERE: [SysReg; 5] = [
    // DC ZVA goes through as well.
    SysReg::DCZID_EL0,
    SysReg::NZCV,
    SysReg::FPSR,
    SysReg::CNTVCT_EL0,
    SysReg::CNTFRQ_EL0,
];
/// It clears 64 bytes here and there.
const ZVA: SysOp = SysOp::new(3, 7, 4, 1);

/// Whether the CPU would do this word without a trap, and otherwise than the guest's. Where words are
/// replaced only once they trap, these have to be looked for.
#[must_use]
pub fn silent(word: u32) -> bool {
    let inst = decode(word);
    match inst {
        Inst::Xpac { hint, .. } => hint,
        Inst::Mrs { reg, .. } | Inst::Msr { reg, .. } => {
            // At EL0 the CPU, or the system under us, answers for op1 3 and for the identity registers.
            reg.op0() == 3 && !HERE.contains(&reg) && (reg.op1() == 3 || reg.crn() == 0)
        }
        Inst::Sys { op, .. } => op != ZVA && op.op1() == 3,
        _ => false,
    }
}

/// The same for the vector instructions, whose newer operations `need` has told already.
fn vector_stays(inst: &Inst) -> bool {
    matches!(
        inst,
        Inst::V3 { .. }
            | Inst::VElem { .. }
            | Inst::V3Long { .. }
            | Inst::VElemLong { .. }
            | Inst::V2 { .. }
            | Inst::VNarrow { .. }
            | Inst::Fcvtl { .. }
            | Inst::Shll { .. }
            | Inst::VAcross { .. }
            | Inst::VPair { .. }
            | Inst::VShift { .. }
            | Inst::VShiftNarrow { .. }
            | Inst::VShiftLong { .. }
            | Inst::VFixed { .. }
            | Inst::VDup { .. }
            | Inst::VDupGp { .. }
            | Inst::VIns { .. }
            | Inst::VInsGp { .. }
            | Inst::VToGp { .. }
            | Inst::VExt { .. }
            | Inst::VTable { .. }
    )
}
