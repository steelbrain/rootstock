//! Loads and stores done in Rust, through [`Memory::read`] and [`Memory::write`]: what `Stub::Mem(0)` asks
//! for, and what the runtime does where the host says [`runtime::AfterFault::ByHand`]
//! (docs/interfaces/host.md, section 6).
//!
//! A device sees every one of these calls, so each is one element of the instruction, in the
//! architecture's order, but for 16 aligned bytes, which are one call, as ARM has them in memory. All
//! accesses come first, then the registers: one that fails changes none.
//!
//! The order that LDAR, STLR and exclusives keep holds here as well, against accesses of units too.
//!
//! What is here is what `memory`, `vector::memory`, `atomics` and DC ZVA of `system` in `xlate` translate, with the
//! forms that have EL0's rights. Anything else is [`Undone::Unknown`].

mod atomics;

use core::sync::atomic::Ordering::{Acquire, Release, SeqCst};
use core::sync::atomic::fence;

use a64::{Addr, Extend, Fill, Inst, Order, Post, Reg, Size, V, Wb, ZVA_BYTES, decode};
use runtime::{Access, Memory, Undone};
use state::Vcpu;
use xlate::{DC_ZVA, cleans_address};

use crate::translator::{address, extended, register};

type Done<T = ()> = Result<T, Undone>;

/// Does the instruction `word`, which is at `vcpu.cpu.pc`, but for the PC.
///
/// # Errors
/// Why it was not done. Then no register has changed.
pub fn access(vcpu: &mut Vcpu, word: u32, memory: &mut dyn Memory) -> Result<(), Undone> {
    let inst = decode(word);
    let mut hand = Hand { vcpu, memory };
    // The literals' are the only ones not from a register.
    let va = match inst {
        Inst::LoadLit { off, .. } | Inst::VLoadLit { off, .. } => {
            hand.vcpu.cpu.pc.wrapping_add_signed(off.into())
        }
        Inst::Prefetch { .. } | Inst::PrefetchLit { .. } => return Ok(()),
        // The host has seen to the address, and there is no more to it: also on a device.
        Inst::Sys { op, .. } if cleans_address(op) => return Ok(()),
        _ => address(&hand.vcpu.cpu, &inst).ok_or(Undone::Unknown)?,
    };
    match inst {
        Inst::Load {
            size,
            fill,
            order,
            rt,
            addr,
            ..
        } => {
            ordered(order, size, va, false)?;
            let value = hand.read(va, size)?;
            acquired(order != Order::No);
            let back = hand.back(addr);
            hand.set(rt, filled(value, size, fill));
            hand.write_back(back);
        }
        Inst::LoadAuth {
            rt, rn, wb, off, ..
        } => {
            let value = hand.read(va, Size::D)?;
            let back = hand.back(Addr::Imm { rn, wb, off });
            hand.set(rt, value);
            hand.write_back(back);
        }
        Inst::LoadLit { size, fill, rt, .. } => {
            let value = hand.read(va, size)?;
            hand.set(rt, filled(value, size, fill));
        }
        Inst::Store {
            size,
            order,
            rt,
            addr,
            ..
        } => {
            ordered(order, size, va, true)?;
            let value = register(&hand.vcpu.cpu, rt);
            if order == Order::No {
                hand.write(va, size, value)?;
            } else {
                // Behind all before it, and before any LDAR that follows, as an `xchg` in a unit is.
                fence(Release);
                hand.write(va, size, value)?;
                fence(SeqCst);
            }
            let back = hand.back(addr);
            hand.write_back(back);
        }
        Inst::LoadPair {
            size,
            fill,
            rt,
            rt2,
            rn,
            wb,
            off,
            ..
        } => {
            let [first, second] = if size == Size::D {
                hand.read_16(va)?
            } else {
                hand.read_words(va)?
            };
            let back = hand.back(Addr::Imm { rn, wb, off });
            hand.set(rt, filled(first, size, fill));
            hand.set(rt2, filled(second, size, fill));
            hand.write_back(back);
        }
        Inst::StorePair {
            size,
            rt,
            rt2,
            rn,
            wb,
            off,
            ..
        } => {
            let values = [rt, rt2].map(|from| register(&hand.vcpu.cpu, from));
            if size == Size::D {
                hand.write_16(va, values)?;
            } else {
                hand.write_words(va, values)?;
            }
            let back = hand.back(Addr::Imm { rn, wb, off });
            hand.write_back(back);
        }
        Inst::VLoad { size, vt, addr } => {
            let value = hand.read_whole(va, size)?;
            hand.set_vector(vt, value);
            let back = hand.back(addr);
            hand.write_back(back);
        }
        Inst::VLoadLit { size, vt, .. } => {
            let value = hand.read_whole(va, size)?;
            hand.set_vector(vt, value);
        }
        Inst::VStore { size, vt, addr } => {
            hand.write_whole(va, size, hand.vector(vt))?;
            let back = hand.back(addr);
            hand.write_back(back);
        }
        Inst::VLoadPair {
            size,
            vt,
            vt2,
            rn,
            wb,
            off,
            ..
        } => {
            let first = hand.read_whole(va, size)?;
            let second = hand.read_whole(nth(va, size, 1), size)?;
            hand.set_vector(vt, first);
            hand.set_vector(vt2, second);
            let back = hand.back(Addr::Imm { rn, wb, off });
            hand.write_back(back);
        }
        Inst::VStorePair {
            size,
            vt,
            vt2,
            rn,
            wb,
            off,
            ..
        } => {
            for (n, from) in (0..).zip([vt, vt2]) {
                hand.write_whole(nth(va, size, n), size, hand.vector(from))?;
            }
            let back = hand.back(Addr::Imm { rn, wb, off });
            hand.write_back(back);
        }
        Inst::VMulti {
            load,
            esz,
            q,
            regs,
            interleave,
            vt,
            rn,
            post,
        } => {
            let lanes = if q { 16 } else { 8 } / esz.bytes() as u8;
            let total = regs * lanes;
            let places = (0..total).map(|n| {
                if interleave {
                    (n % regs, n / regs)
                } else {
                    (n / lanes, n % lanes)
                }
            });
            let before = if load {
                [0; 4]
            } else {
                hand.structure(vt, regs)
            };
            let after = hand.elements(load, esz, va, before, places)?;
            if load {
                hand.set_structure(vt, regs, after);
            }
            hand.step(rn, post, total, esz);
        }
        Inst::VLane {
            load,
            esz,
            lane,
            regs,
            vt,
            rn,
            post,
        } => {
            let before = hand.structure(vt, regs);
            let after = hand.elements(load, esz, va, before, (0..regs).map(|r| (r, lane)))?;
            if load {
                hand.set_structure(vt, regs, after);
            }
            hand.step(rn, post, regs, esz);
        }
        Inst::VLoadDup {
            esz,
            q,
            regs,
            vt,
            rn,
            post,
        } => {
            let first = (0..regs).map(|r| (r, 0));
            let mut values = hand.elements(true, esz, va, [0; 4], first)?;
            for value in &mut values {
                let mut bits = esz.bits();
                while bits < if q { 128 } else { 64 } {
                    *value |= *value << bits;
                    bits *= 2;
                }
            }
            hand.set_structure(vt, regs, values);
            hand.step(rn, post, regs, esz);
        }
        Inst::Sys { op: DC_ZVA, .. } => {
            let block = va & !(u64::from(ZVA_BYTES) - 1);
            for n in 0..ZVA_BYTES / 8 {
                let done = hand.write(nth(block, Size::D, n), Size::D, 0);
                // ARM has the fault where the register points, not where the block starts.
                done.map_err(|undone| match undone {
                    Undone::Fault(Access { va: at, write }) => Undone::Fault(Access {
                        va: at.max(va),
                        write,
                    }),
                    other => other,
                })?;
            }
        }
        _ => atomics::access(&mut hand, &inst, va)?,
    }
    Ok(())
}

/// A load or a store of one general register that does nothing else: no order, no write-back, not with EL0's rights. It is one
/// access where it is aligned, and so what most drivers do with a register of a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plain {
    size: Size,
    /// How a load fills the register. `None`: it is a store.
    fill: Option<Fill>,
    /// What it loads or stores.
    pub rt: Reg,
    /// What its address is made of; [`Reg::ZR`] if there is no second register.
    pub base: Reg,
    pub index: Reg,
    by: By,
}

/// What else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum By {
    Distance(i64),
    Register(Extend, u8),
}

impl Plain {
    #[must_use]
    pub fn of(inst: &Inst) -> Option<Plain> {
        let access = inst.access()?;
        if access.ordered || access.write_back || access.user {
            return None;
        }
        let (size, fill, rt, addr) = match *inst {
            Inst::Load {
                size,
                fill,
                rt,
                addr,
                ..
            } if rt.0 < 31 => (size, Some(fill), rt, addr),
            Inst::Store { size, rt, addr, .. } => (size, None, rt, addr),
            _ => return None,
        };
        let (base, index, by) = match addr {
            Addr::Imm { rn, off, .. } => (rn, Reg::ZR, By::Distance(off.into())),
            Addr::Reg { rn, rm, ext, shift } => (rn, rm, By::Register(ext, shift)),
        };
        (size.bytes() <= 8).then_some(Plain {
            size,
            fill,
            rt,
            base,
            index,
            by,
        })
    }

    #[must_use]
    pub const fn bytes(&self) -> usize {
        self.size.bytes() as usize
    }

    #[must_use]
    pub const fn writes(&self) -> bool {
        self.fill.is_none()
    }

    /// Its address, by the values of its two registers.
    #[must_use]
    pub const fn address(&self, base: u64, index: u64) -> u64 {
        match self.by {
            By::Distance(distance) => base.wrapping_add_signed(distance),
            By::Register(extend, shift) => base.wrapping_add(extended(index, extend) << shift),
        }
    }

    /// What the register of a load gets of these bytes, with zeros above them.
    #[must_use]
    pub fn loaded(&self, bytes: u64) -> u64 {
        self.fill
            .map_or(bytes, |fill| filled(bytes, self.size, fill))
    }
}

/// Behind a load that acquires: no later access comes before it. The CPU of an x86-64 host keeps that order
/// by itself, an arm64 one does not.
fn acquired(acquires: bool) {
    if acquires {
        fence(Acquire);
    }
}

/// The address of element `n` from `va` on.
fn nth(va: u64, size: Size, n: u8) -> u64 {
    va.wrapping_add(u64::from(n) * u64::from(size.bytes()))
}

/// An ordered access must be [`aligned`].
fn ordered(order: Order, size: Size, va: u64, write: bool) -> Done {
    if order == Order::No {
        return Ok(());
    }
    aligned(size.bytes(), va, write)
}

/// An access that must lie within 16 bytes that are aligned, as on a CPU with LSE2, which the guest is
/// told it has.
fn aligned(bytes: u32, va: u64, write: bool) -> Done {
    if va % 16 + u64::from(bytes) > 16 {
        return Err(Undone::Unaligned(Access { va, write }));
    }
    Ok(())
}

/// What a register gets of a loaded value, whose upper bytes are 0.
fn filled(value: u64, size: Size, fill: Fill) -> u64 {
    let above = 64_u32.saturating_sub(size.bits());
    let signed = (value << above).cast_signed() >> above;
    match fill {
        Fill::Zero => value,
        Fill::Sign32 => u64::from(signed as u32),
        Fill::Sign64 => signed.cast_unsigned(),
    }
}

/// A vCPU, and the way to its memory.
struct Hand<'a> {
    vcpu: &'a mut Vcpu,
    memory: &'a mut dyn Memory,
}

impl Hand<'_> {
    // ------------------------------------------------------------------ accesses

    /// One access of up to 8 bytes.
    fn read(&mut self, va: u64, size: Size) -> Done<u64> {
        let mut bytes = [0; 8];
        let to = bytes
            .get_mut(..size.bytes() as usize)
            .ok_or(Undone::Unknown)?;
        self.memory
            .read(self.vcpu, va, to)
            .map_err(|va| Undone::Fault(Access { va, write: false }))?;
        Ok(u64::from_le_bytes(bytes))
    }

    /// One access of up to 8 bytes, the lowest of `value`.
    fn write(&mut self, va: u64, size: Size, value: u64) -> Done {
        let bytes = value.to_le_bytes();
        let from = bytes.get(..size.bytes() as usize).ok_or(Undone::Unknown)?;
        self.memory
            .write(self.vcpu, va, from)
            .map_err(|va| Undone::Fault(Access { va, write: true }))
    }

    /// The same with a register of 16 bytes.
    fn read_whole(&mut self, va: u64, size: Size) -> Done<u128> {
        if size != Size::Q {
            return self.read(va, size).map(u128::from);
        }
        let [low, high] = self.read_16(va)?;
        Ok(u128::from(high) << 64 | u128::from(low))
    }

    fn write_whole(&mut self, va: u64, size: Size, value: u128) -> Done {
        if size != Size::Q {
            return self.write(va, size, value as u64);
        }
        self.write_16(va, [value as u64, (value >> 64) as u64])
    }

    /// 16 bytes: one access where they are aligned, by FEAT_LSE2, and two elsewhere.
    fn read_16(&mut self, va: u64) -> Done<[u64; 2]> {
        if !va.is_multiple_of(16) {
            return Ok([
                self.read(va, Size::D)?,
                self.read(nth(va, Size::D, 1), Size::D)?,
            ]);
        }
        let mut bytes = [0; 16];
        self.memory
            .read(self.vcpu, va, &mut bytes)
            .map_err(|va| Undone::Fault(Access { va, write: false }))?;
        let both = u128::from_le_bytes(bytes);
        Ok([both as u64, (both >> 64) as u64])
    }

    fn write_16(&mut self, va: u64, [low, high]: [u64; 2]) -> Done {
        if !va.is_multiple_of(16) {
            self.write(va, Size::D, low)?;
            return self.write(nth(va, Size::D, 1), Size::D, high);
        }
        let both = u128::from(high) << 64 | u128::from(low);
        self.memory
            .write(self.vcpu, va, &both.to_le_bytes())
            .map_err(|va| Undone::Fault(Access { va, write: true }))
    }

    /// Two words: at once where they lie inside 16 aligned bytes, by FEAT_LSE2, and two accesses elsewhere.
    fn read_words(&mut self, va: u64) -> Done<[u64; 2]> {
        if va % 16 > 8 {
            return Ok([
                self.read(va, Size::S)?,
                self.read(nth(va, Size::S, 1), Size::S)?,
            ]);
        }
        let mut bytes = [0; 8];
        self.memory
            .read_words(self.vcpu, va, &mut bytes)
            .map_err(|va| Undone::Fault(Access { va, write: false }))?;
        let both = u64::from_le_bytes(bytes);
        Ok([both & u64::from(u32::MAX), both >> 32])
    }

    fn write_words(&mut self, va: u64, [low, high]: [u64; 2]) -> Done {
        if va % 16 > 8 {
            self.write(va, Size::S, low)?;
            return self.write(nth(va, Size::S, 1), Size::S, high);
        }
        let both = high << 32 | low & u64::from(u32::MAX);
        self.memory
            .write_words(self.vcpu, va, &both.to_le_bytes())
            .map_err(|va| Undone::Fault(Access { va, write: true }))
    }

    /// The elements of a structure, one after the other from `va` on, between memory and `registers`.
    /// `places` says of each which register it is of, and which lane.
    fn elements(
        &mut self,
        load: bool,
        esz: Size,
        va: u64,
        mut registers: [u128; 4],
        places: impl Iterator<Item = (u8, u8)>,
    ) -> Done<[u128; 4]> {
        for (n, (r, lane)) in (0..).zip(places) {
            let at = nth(va, esz, n);
            let register = registers.get_mut(usize::from(r)).ok_or(Undone::Unknown)?;
            let shift = u32::from(lane) * esz.bits();
            if load {
                let ones = u128::MAX >> (128 - esz.bits());
                let value = u128::from(self.read(at, esz)?);
                *register = *register & !(ones << shift) | value << shift;
            } else {
                self.write(at, esz, (*register >> shift) as u64)?;
            }
        }
        Ok(registers)
    }

    // ------------------------------------------------------------------ registers

    fn set(&mut self, rt: Reg, value: u64) {
        let cpu = &mut self.vcpu.cpu;
        if rt == Reg::SP {
            cpu.sp = value;
        } else if let Some(x) = cpu.x.get_mut(usize::from(rt.0)) {
            *x = value;
        }
    }

    /// The base that an address writes back, and its new value.
    fn back(&self, addr: Addr) -> Option<(Reg, u64)> {
        match addr {
            Addr::Imm { rn, wb, off } if wb != Wb::No => {
                let base = register(&self.vcpu.cpu, rn);
                Some((rn, base.wrapping_add_signed(off.into())))
            }
            _ => None,
        }
    }

    /// Last of all: where the base is loaded too, which ARM leaves open, it is the address that stays.
    fn write_back(&mut self, back: Option<(Reg, u64)>) {
        if let Some((rn, value)) = back {
            self.set(rn, value);
        }
    }

    /// The write-back behind `n` elements of a structure.
    fn step(&mut self, rn: Reg, post: Post, n: u8, esz: Size) {
        let base = register(&self.vcpu.cpu, rn);
        let to = match post {
            Post::No => return,
            Post::Bytes => nth(base, esz, n),
            Post::Reg(rm) => base.wrapping_add(register(&self.vcpu.cpu, rm)),
        };
        self.set(rn, to);
    }

    fn vector(&self, vt: V) -> u128 {
        let [low, high] = self.vcpu.cpu.v[usize::from(vt.0 % 32)];
        u128::from(high) << 64 | u128::from(low)
    }

    fn set_vector(&mut self, vt: V, value: u128) {
        self.vcpu.cpu.v[usize::from(vt.0 % 32)] = [value as u64, (value >> 64) as u64];
    }

    /// The registers of a structure, whose numbers wrap from 31 to 0.
    fn structure(&self, vt: V, regs: u8) -> [u128; 4] {
        let mut values = [0; 4];
        for (r, value) in (0..regs).zip(&mut values) {
            *value = self.vector(V(vt.0 + r));
        }
        values
    }

    fn set_structure(&mut self, vt: V, regs: u8, values: [u128; 4]) {
        for (r, value) in (0..regs).zip(values) {
            self.set_vector(V(vt.0 + r), value);
        }
    }
}
