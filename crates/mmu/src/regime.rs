//! The registers that say how EL1 and EL0 addresses are translated, taken apart once when one of
//! them is written.

use core::fmt;
use core::ops::RangeInclusive;

use el1::Registers;

/// The size of a page and of a page table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Granule {
    K4,
    K16,
    K64,
}

impl Granule {
    pub const fn bits(self) -> u32 {
        match self {
            Granule::K4 => 12,
            Granule::K16 => 14,
            Granule::K64 => 16,
        }
    }

    /// Address bits that one level of tables takes.
    pub const fn stride(self) -> u32 {
        self.bits() - 3
    }
}

/// One half of the address space: from 0 up, or up to the last address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Half {
    pub granule: Granule,
    /// The width of its addresses.
    pub bits: u32,
    /// The physical address of the first table.
    pub table: u64,
    /// The level of the first table, 0 to 3.
    pub first: u32,
    /// The top byte of a data address is not part of it.
    pub tagged: bool,
    /// The same for addresses of code.
    pub tagged_code: bool,
    /// Permissions in table entries don't count for what is below them.
    pub flat_permissions: bool,
    /// EL0 has nothing here, whatever the tables say (E0PD).
    pub el1_only: bool,
}

/// How addresses are translated under given registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Regime {
    /// Translation is on (SCTLR.M). If not, an address is physical and everything is allowed.
    pub on: bool,
    /// A page that can be written cannot be executed (SCTLR.WXN).
    pub writable_never_runs: bool,
    /// The halves; `None` where TCR.EPD turns the walks off.
    pub low: Option<Half>,
    pub high: Option<Half>,
    pub asid: u16,
    pub mair: u64,
    pub pa_bits: u32,
}

/// A setting that this machine doesn't offer, or that the architecture leaves without a meaning. It is written as the sentence that a person
/// reads who tried to start such a system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Addresses of this many bits, in the low (0) or high (1) half.
    Width { half: u8, bits: u32 },
    /// Big-endian tables (SCTLR.EE).
    BigEndian,
    /// The CPU is to set access or dirty flags by itself (TCR.HA, TCR.HD), which its ID registers
    /// say it can't.
    HardwareFlags,
    /// 52-bit addresses (TCR.DS).
    Large,
    /// A TG0 or TG1 without a meaning.
    Granule,
}

impl fmt::Display for Refused {
    fn fmt(&self, to: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            Refused::Width { half, bits } => {
                let whose = if half == 0 { " for its programs" } else { "" };
                let offered = widths(half, false);
                write!(to, "this kernel uses {bits} bits of address{whose}, and ")?;
                if bits < *offered.start() {
                    write!(to, "ARM's least is {}", offered.start())
                } else {
                    write!(to, "Rootstock has {}", offered.end())
                }
            }
            Refused::BigEndian => to.write_str(
                "this kernel has big-endian page tables, and Rootstock reads little-endian ones only",
            ),
            Refused::HardwareFlags => to.write_str(
                "this kernel has the CPU note which pages are used, and Rootstock's doesn't do that",
            ),
            Refused::Large => {
                to.write_str("this kernel uses 52 bits of address, and Rootstock's CPU has not so many")
            }
            Refused::Granule => {
                to.write_str("this kernel asks for a size of page that ARM doesn't have")
            }
        }
    }
}

/// How many bits an address of this half may have.
///
/// The architecture has 25 to 48; x86-64's halves have 47. The low half may have the 48th:
/// Linux gives its map of physical addresses all bits, and what lies up there is done by hand. In a wide machine both have it.
fn widths(half: u8, wide: bool) -> RangeInclusive<u32> {
    25..=if half == 0 || wide { 48 } else { 47 }
}

fn field(value: u64, at: u32, len: u32) -> u64 {
    value >> at & ((1 << len) - 1)
}

/// How many bits an ASID has.
fn asid_mask(tcr: u64) -> u16 {
    if field(tcr, 36, 1) == 0 { 0xff } else { 0xffff }
}

impl Half {
    /// Where the first table is by this half's TTBR.
    fn table_of(&self, ttbr: u64) -> u64 {
        let top = self.granule.bits() + (3 - self.first) * self.granule.stride();
        // The first table may be shorter than a page; it is aligned to its own size, 64 bytes or more.
        let aligned = ((1u64 << (self.bits - top)) * 8).max(64);
        ttbr & 0x0000_ffff_ffff_fffe & !(aligned - 1)
    }
}

impl Regime {
    /// # Errors
    /// A setting this machine cannot carry out. With translation off, nothing is refused.
    pub fn new(r: &Registers) -> Result<Regime, Refused> {
        let on = r.sctlr & 1 != 0;
        let mut regime = Regime {
            on,
            writable_never_runs: field(r.sctlr, 19, 1) != 0,
            low: None,
            high: None,
            asid: 0,
            mair: r.mair,
            // IPS can only make addresses narrower than the CPU has them.
            pa_bits: match field(r.tcr, 32, 3) {
                0 => 32,
                1 => 36,
                2 => 40,
                3 => 42,
                4 => 44,
                _ => 48,
            }
            .min(r.pa_bits),
        };
        let from = if field(r.tcr, 22, 1) == 0 {
            r.ttbr0
        } else {
            r.ttbr1
        };
        regime.asid = (from >> 48) as u16 & asid_mask(r.tcr);
        if !on {
            regime.pa_bits = r.pa_bits;
            return Ok(regime);
        }
        if field(r.sctlr, 25, 1) != 0 {
            return Err(Refused::BigEndian);
        }
        if field(r.tcr, 39, 2) != 0 {
            return Err(Refused::HardwareFlags);
        }
        if field(r.tcr, 59, 1) != 0 {
            return Err(Refused::Large);
        }
        let low = match field(r.tcr, 14, 2) {
            0 => Some(Granule::K4),
            1 => Some(Granule::K64),
            2 => Some(Granule::K16),
            _ => None,
        };
        let high = match field(r.tcr, 30, 2) {
            1 => Some(Granule::K16),
            2 => Some(Granule::K4),
            3 => Some(Granule::K64),
            _ => None,
        };
        // For each half: its number, granule, register, and where TCR keeps its size, EPD, TBI,
        // HPD, TBID and E0PD.
        regime.low = half(0, r.wide, low, r.ttbr0, r.tcr, [0, 7, 37, 41, 51, 55])?;
        regime.high = half(1, r.wide, high, r.ttbr1, r.tcr, [16, 23, 38, 42, 52, 56])?;
        Ok(regime)
    }

    /// Has it be what [`Regime::new`] makes of the registers `now`, if it is that of `of` and only TTBR0 differs: a system goes from program to program
    /// so, thousands of times a second. The ASID and the first table from before, or `None`, and then nothing has changed.
    pub fn go_to_program(&mut self, of: &Registers, now: &Registers) -> Option<(u16, u64)> {
        let ttbr0 = of.ttbr0;
        if (Registers { ttbr0, ..*now }) != *of || !self.on {
            return None;
        }
        let low = self.low.as_mut()?;
        let before = (self.asid, low.table);
        low.table = low.table_of(now.ttbr0);
        if field(now.tcr, 22, 1) == 0 {
            self.asid = (now.ttbr0 >> 48) as u16 & asid_mask(now.tcr);
        }
        Some(before)
    }

    /// The half that `va` belongs to, by bit 55, and whether it is the high one.
    pub(crate) fn half(&self, va: u64) -> (Option<Half>, bool) {
        if va >> 55 & 1 == 0 {
            (self.low, false)
        } else {
            (self.high, true)
        }
    }

    /// All that a walk of `va` takes from the registers, but for how many bits an address has.
    pub(crate) fn says(&self, va: u64) -> [u64; 4] {
        let half = if va >> 55 & 1 == 0 {
            &self.low
        } else {
            &self.high
        };
        let Some(half) = half else { return [0; 4] };
        let sizes = u64::from(half.granule.bits())
            | u64::from(half.bits) << 8
            | u64::from(half.first) << 16
            | u64::from(self.pa_bits) << 24;
        let flags = u64::from(half.flat_permissions)
            | u64::from(half.el1_only) << 1
            | u64::from(self.writable_never_runs) << 2
            | u64::from(self.on) << 3;
        [half.table, sizes, flags, self.mair]
    }

    /// `va` without a tag: the address that a data access or, with `code`, a fetch is about.
    pub fn untag(&self, va: u64, code: bool) -> u64 {
        let (half, high) = self.half(va);
        let tagged = half.is_some_and(|h| if code { h.tagged_code } else { h.tagged });
        match (tagged, high) {
            (false, _) => va,
            (true, false) => va & ((1 << 56) - 1),
            (true, true) => va | 0xff << 56,
        }
    }
}

fn half(
    number: u8,
    wide: bool,
    granule: Option<Granule>,
    ttbr: u64,
    tcr: u64,
    at: [u32; 6],
) -> Result<Option<Half>, Refused> {
    let [size, off, tagged, flat, data_only, el1_only] = at;
    if field(tcr, off, 1) != 0 {
        return Ok(None);
    }
    let granule = granule.ok_or(Refused::Granule)?;
    let bits = 64 - field(tcr, size, 6) as u32;
    if !widths(number, wide).contains(&bits) {
        return Err(Refused::Width { half: number, bits });
    }
    let first = 3 - (bits - granule.bits() - 1) / granule.stride();
    let tagged = field(tcr, tagged, 1) != 0;
    let half = Half {
        granule,
        bits,
        table: 0,
        first,
        tagged,
        tagged_code: tagged && field(tcr, data_only, 1) == 0,
        flat_permissions: field(tcr, flat, 1) != 0,
        el1_only: field(tcr, el1_only, 1) != 0,
    };
    Ok(Some(Half {
        table: half.table_of(ttbr),
        ..half
    }))
}
