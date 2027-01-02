//! What is at ARM-physical addresses, as the monitor reaches it: the RAM, and devices, which are the
//! VMM's. ARM code has both through its own page tables ([`tables`](crate::tables)).
use core::sync::atomic::Ordering::Relaxed;

#[cfg(feature = "checks")]
use alloc::vec::Vec;

#[cfg(feature = "checks")]
use cache::Key;
#[cfg(feature = "checks")]
use runtime::PAGE_WORDS;

use crate::counts::{self, Exit};
use crate::layout::{self, GIB, Layout};
use crate::paging::{DATA, Error, map};
use crate::{aes, hearing, log, percpu, start, system, x86};

/// The ARM system's memory in pieces that the VM has whole. The first 4 GiB of ARM-physical addresses lie
/// apart from the rest, so the RAM may have one on each side.
pub(crate) fn parts(b: &abi::Boot) -> [(u64, u64); 3] {
    let below = (4 * GIB).saturating_sub(b.ram.at).min(b.ram.len);
    [
        (b.ram.at, below),
        (b.ram.at + below, b.ram.len - below),
        (b.firmware.at, b.firmware.len),
    ]
}

/// Maps all of it into the monitor's window under the table `bare`.
pub(crate) fn make(b: &abi::Boot, l: &Layout, bare: u64) -> Result<(), Error> {
    for (at, len) in parts(b) {
        // SAFETY: the tables are new, and the window is the monitor's alone.
        unsafe { map(bare, l.ram + at, b.guest_physical(at), len, DATA)? };
    }
    Ok(())
}

/// Where the monitor has the byte at an ARM-physical address, if it is one of the RAM or the firmware's.
pub(crate) fn ram(at: u64) -> Option<*mut u8> {
    let b = start::boot();
    let holds = |span: abi::Span| at.wrapping_sub(span.at) < span.len;
    (holds(b.ram) || holds(b.firmware)).then(|| (layout::get().ram + at) as *mut u8)
}

/// Where the monitor has these bytes of the RAM, if all are of it.
pub(crate) fn span(at: u64, len: u64) -> Option<*mut u8> {
    let ram = start::boot().ram;
    let before = at.checked_sub(ram.at)?;
    (before < ram.len && len <= ram.len - before).then(|| (layout::get().ram + at) as *mut u8)
}

/// Whether all of this is in memory that a device has: [`abi::Shared::plain`]. If the VMM changes that meanwhile, the answer may be
/// wrong, and this vCPU has an interrupt waiting for which it gives up what it has mapped.
pub(crate) fn is_plain(at: u64, len: u64) -> bool {
    log::shared().plain.iter().any(|span| {
        let [start, all] = span.each_ref().map(|word| word.load(Relaxed));
        let before = at.wrapping_sub(start);
        before < all && len <= all - before
    })
}

/// Where a piece of 1, 2, 4, 8 or 16 bytes is, which is read or written at once.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Piece {
    /// In the RAM: where the monitor has it.
    Ram(*mut u8),
    /// In the interrupt controller, or in what the VMM has at this ARM-physical address, if anything.
    Device(u64),
}

impl Piece {
    pub(crate) fn at(pa: u64) -> Piece {
        ram(pa).map_or(Piece::Device(pa), Piece::Ram)
    }

    /// `bytes` further on, in the same page.
    pub(crate) fn on(self, bytes: usize) -> Piece {
        match self {
            Piece::Ram(at) => Piece::Ram(at.wrapping_add(bytes)),
            Piece::Device(pa) => Piece::Device(pa + bytes as u64),
        }
    }

    /// How many of the next `left` bytes, up to 16 and all on this page, are the next piece. In the RAM an
    /// access that x86 has is one, wherever it is, as other vCPUs may see no half of it: that is how
    /// units do it. A device gets aligned ones of up to `widest` bytes.
    pub(crate) fn reach(self, left: usize, widest: usize) -> usize {
        let (at, most) = match self {
            Piece::Ram(at) if left == 16 => (at.addr() as u64, 16),
            Piece::Ram(_) if left <= 8 && left.is_power_of_two() => return left,
            Piece::Ram(at) => (at.addr() as u64, 8),
            Piece::Device(pa) => (pa, widest),
        };
        most.min(1 << at.trailing_zeros().min(left.ilog2()))
    }

    pub(crate) fn load(self, bytes: usize) -> u128 {
        if let Piece::Device(pa) = self
            && let Some(value) = system::load(pa, bytes)
        {
            return value.into();
        }
        match self {
            // SAFETY: the RAM is mapped for good, `reach` says 16 only at a multiple of 16, and a CPU that
            // runs units has AVX.
            Piece::Ram(at) if bytes == 16 => unsafe { x86::load_16(at) },
            // SAFETY: the RAM is mapped for good.
            Piece::Ram(at) => unsafe { x86::load(at, bytes) }.into(),
            Piece::Device(pa) => device(pa, bytes, None).into(),
        }
    }

    pub(crate) fn store(self, bytes: usize, value: u128) {
        let low = value as u64;
        if let Piece::Device(pa) = self
            && system::store(pa, bytes, low).is_some()
        {
            return;
        }
        match self {
            // SAFETY: as in `load`. The memory is the ARM system's, and no reference of ours is to it.
            Piece::Ram(at) if bytes == 16 => unsafe { x86::store_16(at, value) },
            // SAFETY: likewise.
            Piece::Ram(at) => unsafe { x86::store(at, bytes, low) },
            Piece::Device(pa) => {
                device(pa, bytes, Some(low));
            }
        }
    }
}

/// Reads or, with a `value`, writes 1, 2, 4 or 8 bytes of what the VMM has at an ARM-physical address.
pub(crate) fn device(pa: u64, bytes: usize, value: Option<u64>) -> u64 {
    // What the AES engine is given may be a key, which nobody is to find anywhere.
    counts::device(pa, value.map(|value| if aes::has(pa) { 0 } else { value }));
    let at = window(pa);
    let access = || {
        if let Some(value) = value {
            // SAFETY: the window has the page, and what a device does is the ARM system's affair.
            unsafe { x86::store(at, bytes, value) };
            0
        } else {
            // SAFETY: as above.
            unsafe { x86::load(at, bytes) }
        }
    };
    counts::exit(Exit::Device, || hearing::at_device(pa, access))
}

/// Where this vCPU has the page of an ARM-physical address, until it asks for another.
fn window(pa: u64) -> *mut u8 {
    percpu::window(start::boot().guest_physical(pa))
}

/// The words that a page has now. None, if it is not in the RAM.
#[cfg(feature = "checks")]
pub(crate) fn words<'a>(key: &Key, to: &'a mut Vec<u32>) -> &'a [u32] {
    let words = if key.frame & 1 == 0 {
        PAGE_WORDS
    } else {
        PAGE_WORDS / 4
    };
    to.resize(words, 0);
    let ends = [key.at(0), key.at(words as u32 - 1)].map(ram);
    let [Some(from), Some(_)] = ends else {
        return &[];
    };
    // SAFETY: the RAM is mapped for good, `to` is as long, and a page and words are aligned.
    unsafe { x86::copy_words(from.cast(), to.as_mut_ptr(), words) };
    to
}
