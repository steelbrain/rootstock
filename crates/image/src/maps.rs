//! Register maps, packed: some 60 bytes for what a unit has of them instead of 530. Nearly every map is as the one before it
//! but for a few registers.
//!
//! One is read where the CPU left a unit in the middle, so it may take a moment to unpack.

use alloc::vec::Vec;

use unit::{Home, RegisterMap};

use crate::reader::{Reader, Short, number, varint};

/// Some maps in a row.
#[derive(Clone, Copy)]
pub struct Maps<'a> {
    count: u32,
    /// Where every [`RUN`]th but the first begins, so that a search reads few: a unit may have some hundred.
    runs: &'a [[u8; 4]],
    /// For each map, which registers are elsewhere than in the map before, a bit each in 8 bytes: X0 to X30, SP, V0 to V31.
    /// Of those bytes the ones that are not 0 are there, behind one that says which. Then a byte for each of the
    /// registers that says where. Before the first of a run, all are in their places in `Cpu`.
    bytes: &'a [u8],
}

/// Where each register is, a byte each: X0 to X30, SP, V0 to V31. It is a [`RegisterMap`] in an eighth of the bytes, for
/// whoever is in a hurry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Homes(pub [u8; 64]);

impl Homes {
    /// [`Home::Slot`]: no host has a register 255.
    pub const SLOT: u8 = u8::MAX;
    /// From here on it is [`Home::Smallest`], with the number of a vector register. Below, it is that of [`Home::Reg`].
    pub const SMALLEST: u8 = 0x80;

    #[must_use]
    pub fn of(map: &RegisterMap) -> Homes {
        let mut homes = BEFORE;
        let (x, v) = homes.split_at_mut(32);
        for (to, home) in x.iter_mut().zip(&map.x) {
            *to = code_of(*home);
        }
        for (to, home) in v.iter_mut().zip(&map.v) {
            *to = code_of(*home);
        }
        Homes(homes)
    }

    #[must_use]
    pub fn map(&self) -> RegisterMap {
        map_of(&self.0)
    }

    /// Those of X0 to X30 and SP, and those of V0 to V31.
    #[must_use]
    pub fn halves(&self) -> [&[u8; 32]; 2] {
        let [x, v] = self.0.as_chunks().0 else {
            unreachable!("twice 32 bytes");
        };
        [x, v]
    }
}

const BEFORE: [u8; 64] = [Homes::SLOT; 64];

const RUN: usize = 8;

fn map_of(homes: &[u8; 64]) -> RegisterMap {
    static HOMES: [Home; 256] = {
        let mut homes = [Home::Slot; 256];
        let mut code = 0;
        while code < 256 {
            homes[code] = home_of(code as u8);
            code += 1;
        }
        homes
    };
    let mut map = RegisterMap {
        x: [Home::Slot; 32],
        v: [Home::Slot; 32],
    };
    let (x, v) = homes.split_at(32);
    for (to, &code) in map.x.iter_mut().zip(x) {
        *to = HOMES[usize::from(code)];
    }
    for (to, &code) in map.v.iter_mut().zip(v) {
        *to = HOMES[usize::from(code)];
    }
    map
}

/// Adds maps to `to`, as [`Maps::read`] reads them.
pub fn pack(to: &mut Vec<u8>, maps: impl ExactSizeIterator<Item = Homes>) {
    let count = maps.len();
    let mut runs = Vec::new();
    let mut bytes = Vec::with_capacity(count * 32);
    let mut last = BEFORE;
    for (n, Homes(now)) in maps.enumerate() {
        if n > 0 && n.is_multiple_of(RUN) {
            runs.extend((bytes.len() as u32).to_le_bytes());
            last = BEFORE;
        }
        let which = bytes.len();
        bytes.push(0);
        let mut others = [0; 8];
        let eights = now.as_chunks().0.iter().zip(last.as_chunks().0);
        for (at, (now, last)) in eights.enumerate() {
            others[at] = not_zero(u64::from_le_bytes(*now) ^ u64::from_le_bytes(*last));
            if others[at] != 0 {
                bytes[which] |= 1 << at;
                bytes.push(others[at]);
            }
        }
        bytes.extend(members(u64::from_le_bytes(others)).map(|at| now[at]));
        last = now;
    }
    varint(to, count as u32);
    varint(to, bytes.len() as u32);
    to.extend(runs);
    to.extend(bytes);
}

impl<'a> Maps<'a> {
    pub fn read(read: &mut Reader<'a>) -> Result<Maps<'a>, Short> {
        let (count, len) = (read.varint()?, read.varint()?);
        let runs = read.items(count.div_ceil(RUN as u32).saturating_sub(1))?;
        let bytes = read.bytes(len as usize)?;
        Ok(Maps { count, runs, bytes })
    }

    pub fn bytes(self) -> usize {
        self.bytes.len() + size_of_val(self.runs)
    }

    pub fn count(self) -> usize {
        self.count as usize
    }

    /// Every fault that isn't in the plan asks.
    pub fn get(self, index: usize) -> Option<Homes> {
        let mut bytes = self.run(index / RUN);
        let mut homes = BEFORE;
        for _ in 0..=index % RUN {
            unpack(&mut bytes, &mut homes)?;
        }
        Some(Homes(homes))
    }

    pub fn all(self) -> impl Iterator<Item = Homes> + use<'a> {
        (0..=self.runs.len()).flat_map(move |run| {
            let (mut bytes, mut homes) = (self.run(run), BEFORE);
            core::iter::from_fn(move || unpack(&mut bytes, &mut homes).map(|()| Homes(homes)))
        })
    }

    /// The bytes of a run; none if there is no such run.
    fn run(self, run: usize) -> &'a [u8] {
        let at = |run: usize| match run.checked_sub(1) {
            None => Some(0),
            Some(before) => self.runs.get(before).map(|at| number(at, 0) as usize),
        };
        let bytes = at(run).and_then(|start| {
            let end = at(run + 1).unwrap_or(self.bytes.len());
            self.bytes.get(start..end)
        });
        bytes.unwrap_or_default()
    }
}

/// Takes a map off `bytes`, and changes the one before it to that.
fn unpack(bytes: &mut &[u8], homes: &mut [u8; 64]) -> Option<()> {
    let (&which, mut rest) = bytes.split_first()?;
    let mut others = 0_u64;
    for at in members(which.into()) {
        let (&byte, behind) = rest.split_first()?;
        others |= u64::from(byte) << (8 * at);
        rest = behind;
    }
    let (codes, rest) = rest.split_at_checked(others.count_ones() as usize)?;
    for (at, &code) in members(others).zip(codes) {
        homes[at] = code;
    }
    *bytes = rest;
    Some(())
}

/// A bit for each byte that is not 0.
const fn not_zero(bytes: u64) -> u8 {
    const LOW: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    let high = (((bytes & LOW) + LOW) | bytes) & !LOW;
    // The bit of each byte goes to the last one, to a place of its own.
    ((high >> 7).wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8
}

/// The numbers of the bits that are set, from the lowest on.
fn members(mut bits: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        let first = (bits != 0).then(|| bits.trailing_zeros() as usize);
        bits &= bits.wrapping_sub(1);
        first
    })
}

/// A home as one byte: the number of a host register stands for itself.
pub(crate) const fn code_of(home: Home) -> u8 {
    match home {
        Home::Reg(number) => number,
        Home::Slot => Homes::SLOT,
        Home::Smallest(register) => Homes::SMALLEST | register,
    }
}

pub(crate) const fn home_of(code: u8) -> Home {
    match code {
        Homes::SLOT => Home::Slot,
        Homes::SMALLEST.. => Home::Smallest(code & 31),
        _ => Home::Reg(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_map_is_the_same_unpacked_and_takes_little_if_it_is_like_the_one_before() {
        let first = RegisterMap {
            x: core::array::from_fn(|n| {
                if n < 10 {
                    Home::Reg(n as u8)
                } else {
                    Home::Slot
                }
            }),
            v: core::array::from_fn(|n| {
                if n < 16 {
                    Home::Reg(n as u8)
                } else {
                    Home::Slot
                }
            }),
        };
        let mut second = first.clone();
        (second.x[0], second.x[31]) = (Home::Slot, Home::Reg(15));
        (second.v[0], second.v[31]) = (Home::Smallest(31), Home::Smallest(0));
        let empty = RegisterMap {
            x: [Home::Slot; 32],
            v: [Home::Slot; 32],
        };
        let all = [first, second.clone(), second, empty];
        let mut bytes = Vec::new();
        pack(&mut bytes, all.iter().map(Homes::of));
        let maps = Maps::read(&mut Reader(&bytes)).unwrap();
        assert_eq!(maps.bytes.len(), 4 + (4 + 26) + (4 + 4) + (6 + 27));
        assert_eq!((maps.count(), maps.get(4)), (4, None));
        assert!(maps.all().eq(all.iter().map(Homes::of)));
        for count in [0, 1, RUN, RUN + 1, 5 * RUN - 1] {
            let many: Vec<_> = all.iter().cycle().take(count).cloned().collect();
            let mut bytes = Vec::new();
            pack(&mut bytes, many.iter().map(Homes::of));
            let maps = Maps::read(&mut Reader(&bytes)).unwrap();
            for n in 0..count + RUN {
                assert_eq!(maps.get(n).map(|homes| homes.map()).as_ref(), many.get(n));
            }
        }
    }
}
