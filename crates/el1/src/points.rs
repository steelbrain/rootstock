//! Breakpoints and watchpoints that a debugger has in registers, for EL0: DBGBVR_EL1, DBGBCR_EL1, DBGWVR_EL1 and DBGWCR_EL1. As Arm's
//! pseudocode has them in `AArch64_BreakpointMatch` and `AArch64_WatchpointMatch`, but for those that go by a context or are linked to one.
use core::ops::RangeInclusive;

use state::Vcpu;

use crate::place::Place;

/// The bits of a control register, of both kinds.
pub(crate) mod control {
    /// E: it is on.
    pub(crate) const ON: u64 = 1 << 0;
    /// PMC or PAC: for EL1, and for EL0.
    pub(crate) const EL1: u64 = 1 << 1;
    pub(crate) const EL0: u64 = 1 << 2;
    /// BT: it is no plain address, or linked to another.
    pub(crate) const BREAKPOINT_TYPE: u64 = 0xf << 20;
    /// LSC.
    pub(crate) const LOADS: u64 = 1 << 3;
    pub(crate) const STORES: u64 = 1 << 4;
    /// WT.
    pub(crate) const IS_LINKED: u64 = 1 << 20;
}

/// As many as Apple's CPUs have. Each of EL0's returns to a program looks at all, if one is on.
const BREAKPOINTS: [(Place, Place); 6] = [
    (Place::Dbgbvr0, Place::Dbgbcr0),
    (Place::Dbgbvr1, Place::Dbgbcr1),
    (Place::Dbgbvr2, Place::Dbgbcr2),
    (Place::Dbgbvr3, Place::Dbgbcr3),
    (Place::Dbgbvr4, Place::Dbgbcr4),
    (Place::Dbgbvr5, Place::Dbgbcr5),
];
const WATCHPOINTS: [(Place, Place); 4] = [
    (Place::Dbgwvr0, Place::Dbgwcr0),
    (Place::Dbgwvr1, Place::Dbgwcr1),
    (Place::Dbgwvr2, Place::Dbgwcr2),
    (Place::Dbgwvr3, Place::Dbgwcr3),
];

/// A watchpoint of EL0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Watchpoint {
    /// The addresses, without a tag.
    pub bytes: RangeInclusive<u64>,
    pub loads: bool,
    pub stores: bool,
}

/// Whether any of them is on for EL0.
pub(crate) fn are_on(vcpu: &Vcpu) -> bool {
    let mut all = BREAKPOINTS.into_iter().chain(WATCHPOINTS);
    all.any(|(_, control)| is_on(control.get(vcpu)))
}

const fn is_on(control: u64) -> bool {
    control & control::ON != 0 && control & control::EL0 != 0
}

/// Where a vCPU at EL0 stops, while its context has [`unit::Ctx::POINTS`].
#[must_use]
pub fn breakpoints(vcpu: &Vcpu) -> [Option<u64>; 6] {
    BREAKPOINTS.map(|(value, control)| {
        let control = control.get(vcpu);
        let is_plain = control & control::BREAKPOINT_TYPE == 0;
        (is_on(control) && is_plain).then(|| extended(value.get(vcpu)))
    })
}

/// Which accesses it stops at.
#[must_use]
pub fn watchpoints(vcpu: &Vcpu) -> [Option<Watchpoint>; 4] {
    WATCHPOINTS.map(|(value, control)| {
        let control = control.get(vcpu);
        if !is_on(control) || control & control::IS_LINKED != 0 {
            return None;
        }
        Some(Watchpoint {
            bytes: bytes(extended(value.get(vcpu)), control)?,
            loads: control & control::LOADS != 0,
            stores: control & control::STORES != 0,
        })
    })
}

/// Whether an access of `len` bytes from `va` on, an address without a tag, meets a watchpoint. If so, how far from there the address is that the
/// exception tells: nothing, or where the block of 64 bytes begins that has the first watched byte. ARM has it in a block no larger than that of
/// `DC ZVA`.
#[must_use]
pub fn watched(vcpu: &Vcpu, va: u64, len: u64, write: bool) -> Option<u64> {
    let last = va.saturating_add(len.saturating_sub(1));
    let all = watchpoints(vcpu).into_iter().flatten();
    let its = all.filter(|it| if write { it.stores } else { it.loads });
    let met = its.filter(|it| *it.bytes.start() <= last && *it.bytes.end() >= va);
    let first = met.map(|it| (*it.bytes.start()).max(va)).min()?;
    Some((first & !63).max(va) - va)
}

/// An address as they have it: the bits above the 48 of an address repeat its highest.
const fn extended(value: u64) -> u64 {
    ((value << 15).cast_signed() >> 15).cast_unsigned()
}

/// The bytes that a watchpoint is for: a block whose size is a power of two (MASK), or some that lie side by side in 8 (BAS). ARM leaves open
/// what those say that aren't so: then these are all from the first to the last.
fn bytes(value: u64, control: u64) -> Option<RangeInclusive<u64>> {
    let mask = control >> 24 & 31;
    if mask >= 3 {
        let below = (1 << mask) - 1;
        return Some(value & !below..=value | below);
    }
    // Of 4 bytes, if the address is no multiple of 8.
    let (from, bytes) = if value & 4 == 0 {
        (value & !7, control >> 5 & 0xff)
    } else {
        (value & !3, control >> 5 & 0xf)
    };
    let last = bytes.checked_ilog2()?;
    Some(from + u64::from(bytes.trailing_zeros())..=from + u64::from(last))
}
