//! The same controller once more, written from the text and pseudocode of the specification with no
//! thought of speed or of several vCPUs at once. It shares nothing with the crate's own code but the
//! types of its interface. The tests hold the two together.

use std::vec;
use std::vec::Vec;

use crate::{Frame, Signal};

/// Section 4.1.2: what there is to know of one interrupt.
#[derive(Clone)]
struct Interrupt {
    enabled: bool,
    group: usize,
    edge: bool,
    line: bool,
    /// Pending other than by a level.
    set_pending: bool,
    active: bool,
    priority: u8,
    /// GICD_IROUTER.
    routing_mode: bool,
    affinity: [u8; 4],
}

impl Interrupt {
    fn new(edge: bool) -> Interrupt {
        Interrupt {
            enabled: false,
            group: 0,
            edge,
            line: false,
            set_pending: false,
            active: false,
            priority: 0,
            routing_mode: false,
            affinity: [0; 4],
        }
    }

    fn pending(&self) -> bool {
        self.set_pending || (!self.edge && self.line)
    }
}

struct Pe {
    /// SGIs and PPIs.
    own: Vec<Interrupt>,
    processor_sleep: bool,
    pmr: u8,
    bpr: [u8; 2],
    eoi_mode: bool,
    cbpr: bool,
    igrpen: [bool; 2],
    /// ICC_AP0R0_EL1 and ICC_AP1R0_EL1.
    ap: [u32; 2],
}

pub(crate) struct Model {
    /// How many PEs differ in Aff0 alone.
    in_aff0: usize,
    enable_group: [bool; 2],
    pes: Vec<Pe>,
    spis: Vec<Interrupt>,
}

/// One thing that happens to a controller.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Op {
    Read(Frame, u32, u32),
    Write(Frame, u32, u32, u64),
    /// By op1, CRn, CRm and op2, as all of them have op0 = 3.
    Mrs(usize, [u16; 4]),
    Msr(usize, [u16; 4], u64),
    Ppi(usize, u32, bool),
    /// The lines of 64 SPIs: their levels, and which have gone up.
    Lines(usize, u64, u64),
    ResetInterface(usize),
}

const INTID_SPURIOUS: u32 = 1023;

impl Model {
    pub(crate) fn new(cpus: usize, spis: usize, in_aff0: usize) -> Model {
        let own: Vec<_> = (0..32).map(|n| Interrupt::new(n < 16)).collect();
        let pe = || Pe {
            own: own.clone(),
            processor_sleep: true,
            pmr: 0,
            bpr: [2, 3],
            eoi_mode: false,
            cbpr: false,
            igrpen: [false; 2],
            ap: [0; 2],
        };
        Model {
            in_aff0,
            enable_group: [false; 2],
            pes: (0..cpus).map(|_| pe()).collect(),
            spis: vec![Interrupt::new(false); spis],
        }
    }

    /// What is read, 0 for the ones that read nothing, or `None` where the controller refuses.
    pub(crate) fn apply(&mut self, op: Op) -> Option<u64> {
        match op {
            Op::Read(frame, offset, size) => return self.memory(frame, offset, size, None),
            Op::Write(frame, offset, size, value) => {
                self.memory(frame, offset, size, Some(value))?;
            }
            Op::Mrs(cpu, register) => return self.mrs(cpu, register),
            Op::Msr(cpu, register, value) => self.msr(cpu, register, value)?,
            Op::Ppi(cpu, intid, high) => {
                let ppi = &mut self.pes[cpu].own[intid as usize];
                ppi.set_pending |= ppi.edge && high && !ppi.line;
                ppi.line = high;
            }
            Op::Lines(word, level, raised) => {
                for (n, spi) in self.spis.iter_mut().skip(64 * word).take(64).enumerate() {
                    spi.line = level >> n & 1 == 1;
                    spi.set_pending |= spi.edge && raised >> n & 1 == 1;
                }
            }
            Op::ResetInterface(cpu) => {
                let pe = &mut self.pes[cpu];
                (pe.pmr, pe.bpr, pe.eoi_mode, pe.cbpr) = (0, [2, 3], false, false);
                (pe.igrpen, pe.ap) = ([false; 2], [0; 2]);
            }
        }
        Some(0)
    }

    pub(crate) fn signal(&self, cpu: usize) -> Option<Signal> {
        if self.pes[cpu].processor_sleep {
            let waits = |intid| {
                let interrupt = self.get(cpu, intid);
                self.forwarded(cpu, intid) && self.enable_group[interrupt.group]
            };
            return (0..self.end()).any(waits).then_some(Signal::Wake);
        }
        let set = self.highest_priority_pending(cpu);
        if !self.can_signal(cpu, set) {
            return None;
        }
        Some([Signal::Fiq, Signal::Irq][self.get(cpu, set).group])
    }

    fn end(&self) -> u32 {
        32 + self.spis.len() as u32
    }

    fn get(&self, cpu: usize, intid: u32) -> &Interrupt {
        match intid {
            0..32 => &self.pes[cpu].own[intid as usize],
            _ => &self.spis[intid as usize - 32],
        }
    }

    fn get_mut(&mut self, cpu: usize, intid: u32) -> &mut Interrupt {
        match intid {
            0..32 => &mut self.pes[cpu].own[intid as usize],
            _ => &mut self.spis[intid as usize - 32],
        }
    }

    /// Aff3 to Aff0.
    fn affinity(&self, cpu: usize) -> [u8; 4] {
        let [aff1, aff0] = [cpu / self.in_aff0, cpu % self.in_aff0];
        [0, 0, aff1 as u8, aff0 as u8]
    }

    /// GICD_TYPER.RSS and ICC_CTLR_EL1.RSS: "targeted SGIs with affinity level 0 values of 0 - 255 are supported".
    fn rss(&self) -> bool {
        (0..self.pes.len()).any(|cpu| self.affinity(cpu)[3] > 15)
    }

    /// Section 2.3.2.
    fn participates(&self, cpu: usize, group: usize) -> bool {
        !self.pes[cpu].processor_sleep && self.pes[cpu].igrpen[group]
    }

    /// The interrupt is pending, enabled and not active, and routed to this PE.
    fn forwarded(&self, cpu: usize, intid: u32) -> bool {
        let interrupt = self.get(cpu, intid);
        if !interrupt.pending() || interrupt.active || !interrupt.enabled {
            return false;
        }
        if intid < 32 {
            return true;
        }
        if !interrupt.routing_mode {
            return interrupt.affinity == self.affinity(cpu);
        }
        let cpus = self.pes.len();
        (0..cpus)
            .map(|n| (intid as usize + n) % cpus)
            .find(|cpu| self.participates(*cpu, interrupt.group))
            == Some(cpu)
    }

    fn highest_priority_pending(&self, cpu: usize) -> u32 {
        let mut best = INTID_SPURIOUS;
        if self.pes[cpu].processor_sleep {
            return best;
        }
        for intid in 0..self.end() {
            let interrupt = self.get(cpu, intid);
            if self.forwarded(cpu, intid)
                && self.enable_group[interrupt.group]
                && self.pes[cpu].igrpen[interrupt.group]
                && (best == INTID_SPURIOUS || interrupt.priority < self.get(cpu, best).priority)
            {
                best = intid;
            }
        }
        best
    }

    /// GetHighestActivePriority
    fn running_priority(&self, cpu: usize) -> u8 {
        let ap = self.pes[cpu].ap;
        for level in 0..32 {
            if (ap[0] | ap[1]) >> level & 1 == 1 {
                return level * 8;
            }
        }
        0xff
    }

    /// GetHighestActiveGroup
    fn highest_active_group(&self, cpu: usize) -> Option<usize> {
        let ap = self.pes[cpu].ap;
        (0..32).find_map(|level| (0..2).find(|group| ap[*group] >> level & 1 == 1))
    }

    /// GroupBits, for a PE without EL3, whose group 1 is the Non-secure one.
    fn group_bits(&self, cpu: usize, priority: u8, group: usize) -> u8 {
        let pe = &self.pes[cpu];
        let bpr = if group == 0 || pe.cbpr {
            pe.bpr[0]
        } else {
            pe.bpr[1] - 1
        };
        // Ones(7-bpr):Zeros(bpr+1)
        let mut mask = 0;
        for bit in bpr + 1..8 {
            mask |= 1 << bit;
        }
        priority & mask
    }

    /// CanSignalInterrupt
    fn can_signal(&self, cpu: usize, set: u32) -> bool {
        if set == INTID_SPURIOUS {
            return false;
        }
        let Interrupt {
            priority, group, ..
        } = *self.get(cpu, set);
        if priority >= self.pes[cpu].pmr {
            return false;
        }
        let running = self.running_priority(cpu);
        running == 0xff
            || self.group_bits(cpu, priority, group) < self.group_bits(cpu, running & 0xfe, group)
    }

    /// ICC_IAR0_EL1 and ICC_IAR1_EL1
    fn iar(&mut self, cpu: usize, group: usize) -> u32 {
        let id = self.highest_priority_pending(cpu);
        if !self.can_signal(cpu, id) || self.get(cpu, id).group != group {
            return INTID_SPURIOUS;
        }
        let priority = self.get(cpu, id).priority;
        let interrupt = self.get_mut(cpu, id);
        interrupt.active = true;
        interrupt.set_pending = false;
        let level = self.group_bits(cpu, priority, group) / 8;
        self.pes[cpu].ap[group] |= 1 << level;
        id
    }

    /// ICC_EOIR0_EL1 and ICC_EOIR1_EL1
    fn eoir(&mut self, cpu: usize, group: usize, id: u32) {
        if id >= self.end() || self.highest_active_group(cpu) != Some(group) {
            return;
        }
        let ap = self.pes[cpu].ap[group];
        self.pes[cpu].ap[group] = ap & !(1 << ap.trailing_zeros());
        if !self.pes[cpu].eoi_mode && self.get(cpu, id).group == group {
            self.get_mut(cpu, id).active = false;
        }
    }

    fn mrs(&mut self, cpu: usize, register: [u16; 4]) -> Option<u64> {
        let pe = &self.pes[cpu];
        Some(match register {
            [0, 4, 6, 0] => pe.pmr.into(),
            [0, 12, 8, 0] => self.iar(cpu, 0).into(),
            [0, 12, 12, 0] => self.iar(cpu, 1).into(),
            [0, 12, 8 | 12, 2] => {
                let id = self.highest_priority_pending(cpu);
                let group = usize::from(register[2] == 12);
                if id != INTID_SPURIOUS && self.get(cpu, id).group == group {
                    id.into()
                } else {
                    INTID_SPURIOUS.into()
                }
            }
            [0, 12, 8, 3] => pe.bpr[0].into(),
            [0, 12, 12, 3] if pe.cbpr => (pe.bpr[0] + 1).min(7).into(),
            [0, 12, 12, 3] => pe.bpr[1].into(),
            [0, 12, 8, 4] => pe.ap[0].into(),
            [0, 12, 9, 0] => pe.ap[1].into(),
            [0, 12, 11, 3] => self.running_priority(cpu).into(),
            [0, 12, 12, 4] => {
                // RSS, A3V, PRIbits = 4, EOImode, CBPR
                0x4_0000 * u64::from(self.rss())
                    + 0x8000
                    + 0x400
                    + 2 * u64::from(pe.eoi_mode)
                    + u64::from(pe.cbpr)
            }
            [0, 12, 12, 5] => 7,
            [0, 12, 12, 6] => pe.igrpen[0].into(),
            [0, 12, 12, 7] => pe.igrpen[1].into(),
            _ => return None,
        })
    }

    fn msr(&mut self, cpu: usize, register: [u16; 4], value: u64) -> Option<()> {
        let id = value as u32 & 0xff_ffff;
        let pe = &mut self.pes[cpu];
        match register {
            [0, 4, 6, 0] => pe.pmr = value as u8 & 0xf8,
            [0, 12, 8, 1] => self.eoir(cpu, 0, id),
            [0, 12, 12, 1] => self.eoir(cpu, 1, id),
            [0, 12, 11, 1] => {
                if pe.eoi_mode && id < self.end() {
                    self.get_mut(cpu, id).active = false;
                }
            }
            [0, 12, 8, 3] => pe.bpr[0] = (value as u8 & 7).max(2),
            [0, 12, 12, 3] if pe.cbpr => {}
            [0, 12, 12, 3] => pe.bpr[1] = (value as u8 & 7).max(3),
            [0, 12, 8, 4] => pe.ap[0] = value as u32,
            [0, 12, 9, 0] => pe.ap[1] = value as u32,
            [0, 12, 12, 4] => {
                pe.eoi_mode = value & 2 != 0;
                pe.cbpr = value & 1 != 0;
            }
            [0, 12, 12, 5] => {}
            [0, 12, 12, 6] => pe.igrpen[0] = value & 1 != 0,
            [0, 12, 12, 7] => pe.igrpen[1] = value & 1 != 0,
            [0, 12, 11, op2 @ 5..=7] => self.sgi(cpu, value, op2 == 5),
            _ => return None,
        }
        Some(())
    }

    /// Table 12-14, with GICD_CTLR.DS == 1: ICC_SGI1R_EL1 is `both`.
    fn sgi(&mut self, from: usize, value: u64, both: bool) {
        let intid = (value >> 24 & 15) as usize;
        let to_others = value >> 40 & 1 == 1;
        for cpu in 0..self.pes.len() {
            let [aff3, aff2, aff1, aff0] = self.affinity(cpu);
            let listed = value >> 48 & 0xff == u64::from(aff3)
                && value >> 32 & 0xff == u64::from(aff2)
                && value >> 16 & 0xff == u64::from(aff1)
                && (!self.rss() || value >> 44 & 15 == u64::from(aff0 / 16))
                && value >> (aff0 % 16) & 1 == 1;
            let sgi = &mut self.pes[cpu].own[intid];
            if (if to_others { cpu != from } else { listed }) && (both || sgi.group == 0) {
                sgi.set_pending = true;
            }
        }
    }

    /// Reads, or writes if there is a value. A 64-bit register is two of 32 bits here.
    fn memory(&mut self, frame: Frame, offset: u32, size: u32, write: Option<u64>) -> Option<u64> {
        let (pe, offset) = match frame {
            Frame::Distributor => (None, offset),
            Frame::Redistributors => (Some((offset >> 17) as usize), offset & 0x1_ffff),
        };
        if pe.is_some_and(|pe| pe >= self.pes.len()) {
            return None;
        }
        let priorities = match frame {
            Frame::Distributor => 0x400..0x7fc,
            Frame::Redistributors => 0x1_0400..0x1_0420,
        };
        let wide = match frame {
            Frame::Distributor => 0x6100..0x7fe0,
            Frame::Redistributors => 8..16,
        };
        if priorities.contains(&offset) && size == 1 {
            let shift = offset % 4 * 8;
            return match write {
                None => Some(self.word(pe, offset & !3, None)? >> shift & 0xff),
                Some(value) => {
                    let old = self.word(pe, offset & !3, None)?;
                    let new = old & !(0xff << shift) | (value & 0xff) << shift;
                    self.word(pe, offset & !3, Some(new))
                }
            };
        }
        if wide.contains(&offset) && size == 8 && offset.is_multiple_of(8) {
            let low = self.word(pe, offset, write.map(|value| value & 0xffff_ffff))?;
            let high = self.word(pe, offset + 4, write.map(|value| value >> 32))?;
            return Some(high << 32 | low);
        }
        if size != 4 || !offset.is_multiple_of(4) {
            return None;
        }
        self.word(pe, offset, write.map(|value| value & 0xffff_ffff))
    }

    /// A register of 32 bits.
    fn word(&mut self, pe: Option<usize>, offset: u32, write: Option<u64>) -> Option<u64> {
        let supported = (32 + self.spis.len()).div_ceil(32) as u32 * 32;
        // The interrupts have the same offsets in the distributor and in SGI_base.
        let (base, offset) = match (pe, offset) {
            (None, _) => (true, offset),
            (Some(_), 0x1_0000..) => (true, offset - 0x1_0000),
            (Some(_), _) => (false, offset),
        };
        if base && pe.is_some() && !matches!(offset, 0x80..0xf84) {
            return None;
        }
        let first = match offset {
            0x80..0x400 if base => offset % 0x80 * 8,
            0x400..0x7fc if base => offset - 0x400,
            0xc00..0xd00 if base => (offset - 0xc00) * 4,
            0x6100..0x7fe0 if base => (offset - 0x6000) / 8,
            0xd00..0xd80 | 0xe00..0xf00 | 0xf80..0x1000 if base => {
                // GICx_IGRPMODR, GICx_NSACR, GICx_INMIR: nothing without a second security state and
                // without NMIs. A redistributor has one of each.
                return (pe.is_none() || offset % 0x80 == 0 && offset != 0xe80).then_some(0);
            }
            _ => return self.other(pe, offset, write),
        };
        if first >= if pe.is_some() { 32 } else { supported } {
            return None;
        }
        // One or two fields of every register, by the bit it starts at.
        let mut read = 0;
        for bit in 0..32 {
            let (intid, field) = match offset {
                0x80..0x400 => (first + bit, bit),
                0x400..0x7fc => (first + bit / 8, bit % 8),
                0xc00..0xd00 => (first + bit / 2, bit % 2),
                _ => (first, bit),
            };
            // SGIs and PPIs are the redistributors' business.
            if (intid < 32) != pe.is_some() || intid >= self.end() {
                continue;
            }
            let new = write.map(|value| value >> bit & 1 == 1);
            let interrupt = self.get_mut(pe.unwrap_or(0), intid);
            read |= u64::from(interrupt.bit(offset, intid, field, new)) << bit;
        }
        Some(read)
    }

    /// The registers that are not about interrupts one by one.
    fn other(&mut self, pe: Option<usize>, offset: u32, write: Option<u64>) -> Option<u64> {
        if let 0xffd0..0x1_0000 = offset {
            let part = if pe.is_none() { 0x92 } else { 0x93 };
            return Some(match offset & 0xff {
                0xd0 => 0x44,
                0xe0 => part,
                0xe4 => 0xb4,
                0xe8 => 0x3b,
                0xf0 => 0x0d,
                0xf4 => 0xf0,
                0xf8 => 0x05,
                0xfc => 0xb1,
                _ => 0,
            });
        }
        let lines = (32 + self.spis.len()).div_ceil(32) as u64 - 1;
        let cpus = self.pes.len();
        Some(match (pe, offset) {
            (None, 0) => {
                if let Some(value) = write {
                    self.enable_group = [value & 1 != 0, value & 2 != 0];
                }
                let [zero, one] = self.enable_group.map(u64::from);
                0x50 + 2 * one + zero
            }
            (None, 4) => 0x0400_0000 * u64::from(self.rss()) + 0x0148_0000 + lines,
            (None, 8) | (Some(_), 4) => 0x43b,
            (None, 0xc | 0x10) | (Some(_), 0 | 0x10) => 0,
            (Some(pe), 8) => {
                let last = u64::from(pe == cpus - 1);
                (pe as u64) * 0x100 + last * 0x10
            }
            (Some(pe), 0xc) => {
                let [_, _, aff1, aff0] = self.affinity(pe);
                u64::from(aff1) * 0x100 + u64::from(aff0)
            }
            (Some(pe), 0x14) => {
                if let Some(value) = write {
                    self.pes[pe].processor_sleep = value & 2 != 0;
                }
                if self.pes[pe].processor_sleep { 6 } else { 0 }
            }
            _ => return None,
        })
    }
}

impl Interrupt {
    /// Writes one bit of the register at `offset`, if there is a new one, and reads it.
    fn bit(&mut self, offset: u32, intid: u32, bit: u32, new: Option<bool>) -> bool {
        let one = new == Some(true);
        let assign = |word: &mut u8| {
            if let Some(new) = new {
                *word = *word & !(1 << (bit % 8)) | u8::from(new) << (bit % 8);
            }
            *word >> (bit % 8) & 1 == 1
        };
        match offset {
            0x80..0x100 => {
                if let Some(new) = new {
                    self.group = usize::from(new);
                }
                self.group == 1
            }
            0x100..0x180 => {
                self.enabled |= one;
                self.enabled
            }
            0x180..0x200 => {
                self.enabled &= !one;
                self.enabled
            }
            0x200..0x280 => {
                self.set_pending |= one;
                self.pending()
            }
            0x280..0x300 => {
                self.set_pending &= !one;
                self.pending()
            }
            0x300..0x380 => {
                self.active |= one;
                self.active
            }
            0x380..0x400 => {
                self.active &= !one;
                self.active
            }
            0x400..0x7fc => bit >= 3 && assign(&mut self.priority),
            0xc00..0xd00 => {
                if let Some(new) = new
                    && bit == 1
                    && intid >= 16
                {
                    self.edge = new;
                }
                bit == 1 && self.edge
            }
            // GICD_IROUTER, its high half at 4 to 7.
            _ if offset % 8 == 4 => bit < 8 && assign(&mut self.affinity[0]),
            _ => match bit {
                0..8 => assign(&mut self.affinity[3]),
                8..16 => assign(&mut self.affinity[2]),
                16..24 => assign(&mut self.affinity[1]),
                31 => {
                    self.routing_mode = new.unwrap_or(self.routing_mode);
                    self.routing_mode
                }
                _ => false,
            },
        }
    }
}
