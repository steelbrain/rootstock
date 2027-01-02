//! The memory behind each vCPU's shadow page tables, and what `mmu` needs of the CPU to use them.
//!
//! Every table has the monitor's slot, whose entry is the same in all tables of a vCPU and never changes. Each vCPU has another one there, as its
//! ring 3 is to reach its own registers alone ([`vcpus::make_own`](crate::vcpus::make_own)).
use alloc::vec::Vec;
use core::cell::Cell;
use core::sync::atomic::{AtomicU64, Ordering::*};

use mmu::{Hardware, SETS, Shadow, Shape, Tables};

use crate::codes::Watched;
use crate::frames::FRAME;
use crate::heap::{begun, reach, zeroed, zeroed_row};
use crate::layout;
use crate::lock::Once;
use crate::paging::ADDRESS;
use crate::vcpus::El;
use crate::x86::{self, CR4_PCIDE};
use crate::{guest, heap, host, log, patience, percpu, shares, start};

/// 64 bits of a table.
const WORD: u64 = 8;

struct Memory {
    shape: Shape,
    /// The physical address of what all vCPUs share.
    shared: u64,
    shared_words: usize,
    /// Of each vCPU's own words, which are a power of two of them.
    cpus: Vec<u64>,
    cpu_bits: u32,
    /// Of the words about each page of the ARM system's RAM.
    pages: u64,
    /// The first ARM-physical address of those.
    ram: u64,
    /// The CPU's TLB tells tables apart by a tag.
    tags: bool,
    /// It has the instruction that empties the TLB at once.
    invpcid: bool,
}

static MEMORY: Once<Memory> = Once::new();

/// Takes the memory from the heap: half of what is left. The first vCPU calls it once.
pub(crate) fn make(cpus: usize) {
    /// 128 KiB. A vCPU that sleeps through more `TLBI`s than this throws all its tables away: macOS does some 15,000 in a busy
    /// second, and an idle vCPU may sleep for some 100 ms. To work through as many takes about as long as to fill a few hundred
    /// pages again, so more would gain little.
    const LOG: usize = 8192;
    /// Large pages of the RAM are told apart by whole ones.
    const LARGE: u64 = 1 << 21;
    /// macOS does some hundred `TLBI`s of all in a second when much is going on.
    const SETTLED: u32 = 32;
    /// Some 20 to 40 µs if none is in a cache.
    const SLICE: u64 = 1024;
    let ram = start::boot().ram;
    let pages = if ram.at.is_multiple_of(LARGE) {
        (ram.len / LARGE * LARGE / FRAME) as usize
    } else {
        0
    };
    let (left, memory) = (heap::left(), ram.len);
    let too_little = || -> ! {
        log::crash(format_args!(
            "the monitor has {} MiB for its tables, too little for a guest with {} GiB of memory and {cpus} vCPUs: it needs more, or the guest less of either",
            left * FRAME / (1 << 20),
            memory / layout::GIB
        ))
    };
    let order = shares::page_tables(left, cpus as u64);
    // Each vCPU has a power of two of frames, of which the first few hold words about the others and the RAM.
    let all = 1usize << order;
    let shape = |frames| Shape {
        cpus,
        frames,
        sets: SETS,
        log: LOG,
        pages,
        settled: SETTLED,
        slice: SLICE,
    };
    let fits = |frames: &usize| shape(*frames).cpu_words() <= all * 512;
    // `Shadow::new` takes no fewer than 16.
    let Some(frames) = (16..all).rev().find(fits) else {
        too_little()
    };
    let shape = shape(frames);
    let shared = (shape.shared_words() / 512).next_power_of_two().ilog2();
    let (Some(shared), Some(cpus), Some(of_pages)) = (
        zeroed(shared as usize),
        (0..cpus)
            .map(|_| begun(order as usize, shape.zero_words() / 512))
            .collect(),
        // 8 bytes for each 4 KiB of the RAM: 128 MiB for 64 GiB.
        zeroed_row(pages.div_ceil(512).max(1) as u64),
    ) else {
        too_little()
    };
    MEMORY.set(Memory {
        shape,
        shared,
        shared_words: shape.shared_words(),
        cpus,
        cpu_bits: order + 9,
        pages: of_pages,
        ram: ram.at,
        tags: x86::read_cr4() & CR4_PCIDE != 0,
        invpcid: x86::cpuid(7, 0).ebx & 1 << 10 != 0,
    });
}

/// Tables of vCPU `number`, which holds none yet.
pub(crate) fn shadow(number: usize) -> Shadow {
    let slot = layout::get().slot;
    let at = start::own(number as u32) + slot as u64 * WORD;
    // SAFETY: the monitor's own table, which nobody changes any more.
    let ours = unsafe { reach(at).cast::<u64>().read() };
    let here = Here { number };
    let mut shadow = Shadow::new(&here, MEMORY.get().shape, number, Some((slot, ours)));
    if start::boot().is_wide() {
        shadow.widen(&here, host::layout(), PATIENCE);
    }
    shadow
}

/// So often a program of a wide machine finds its pages where the kernel has others before it gets a top table of its own: some 100 us.
const PATIENCE: u32 = 100;

/// The two top tables of a program whose addresses clash with the kernel's: what CR3 is to be at each level, by [`El`], without the bit that
/// keeps what the TLB has. EL0's is 0 while no such program is in use, and the other one only counts if there is one.
pub(crate) struct Tops {
    values: [Cell<u64>; 2],
    /// Something was forgotten with the other one in use.
    stale: [Cell<bool>; 2],
    /// Whose is in use.
    now: Cell<usize>,
    /// The sets that were left while EL1's was behind, a bit for each by its tag less 1: what the TLB has under these goes before they are used.
    left: Cell<u64>,
}
const _: () = assert!(SETS <= u64::BITS as usize);

impl Tops {
    /// Has the CPU use `el`'s, in front of code of that level.
    #[inline(always)]
    pub(crate) fn enter(&self, el: El) {
        if self.are_two() && self.now.get() != el as usize {
            self.change(el);
        }
    }

    fn are_two(&self) -> bool {
        self.values[El::El0 as usize].get() != 0
    }

    #[inline(never)]
    fn change(&self, el: El) {
        let to = el as usize;
        self.now.set(to);
        let keep = MEMORY.get().tags && !self.stale[to].replace(false);
        let value = self.values[to].get() | u64::from(keep) << 63;
        // SAFETY: both have the monitor's slot, as all have.
        unsafe { x86::write_cr3(value) };
    }

    /// Something was forgotten with the one in use.
    fn forgets(&self) {
        if self.are_two() {
            self.stale[1 - self.now.get()].set(true);
        }
    }

    /// The set with the tag `to` comes into use instead of the one before. Whether what the TLB has under `to` is as good as it was when that was left.
    fn is_good(&self, to: u16) -> bool {
        let el1 = El::El1 as usize;
        let bit = |tag: u64| 1 << (tag - 1);
        let mut left = self.left.get();
        // EL0's tag is emptied each time that its set comes into use. EL1's isn't, and something may have been forgotten since EL1 ran.
        if self.are_two() && self.stale[el1].get() {
            left |= bit(self.values[el1].get() & 0xfff);
        }
        self.left.set(left & !bit(to.into()));
        left & bit(to.into()) == 0
    }
}

/// The vCPU that asks.
#[derive(Clone, Copy)]
pub(crate) struct Here {
    pub(crate) number: usize,
}

/// The physical address of a word.
fn physical(word: usize) -> u64 {
    let m = MEMORY.get();
    let (start, word) = match word.checked_sub(m.shared_words) {
        None => (m.shared, word),
        Some(own) => match m.cpus.get(own >> m.cpu_bits) {
            Some(cpu) => (*cpu, own & ((1 << m.cpu_bits) - 1)),
            None => (m.pages, word - m.shape.states()),
        },
    };
    start + word as u64 * WORD
}

fn at(word: usize) -> &'static AtomicU64 {
    // SAFETY: a word of the tables' memory, which is mapped for good. All accesses are atomic: other
    // vCPUs read it, and so does the CPU by itself.
    unsafe { AtomicU64::from_ptr(reach(physical(word)).cast()) }
}

impl Tables for Here {
    fn read(&self, at: u64) -> Option<u64> {
        // SAFETY: eight bytes of the ARM system's memory, which ends at a multiple of any page. Others
        // may be writing them, so they are read at once.
        Some(unsafe { AtomicU64::from_ptr(guest::ram(at)?.cast()) }.load(Acquire))
    }

    fn read_line(&self, at: u64) -> Option<[u64; 8]> {
        let line = guest::ram(at)
            .filter(|_| at.is_multiple_of(64))?
            .cast::<u64>();
        Some(core::array::from_fn(|n| {
            // SAFETY: a line lies in one page.
            let word = unsafe { line.add(n) };
            // SAFETY: as above.
            unsafe { AtomicU64::from_ptr(word) }.load(Acquire)
        }))
    }
}

impl Watched for Here {
    fn unwritten(&self, at: u64) -> Option<u64> {
        mmu::unwritten(self, &MEMORY.get().shape, at)
    }
}

/// How often a vCPU has given up the kernel's half of its tables for want of frames, all together. Each time takes it thousands of new ones.
pub(crate) static KERNELS_GIVEN_UP: AtomicU64 = AtomicU64::new(0);

impl Hardware for Here {
    fn load(&self, word: usize) -> u64 {
        at(word).load(Acquire)
    }

    fn store(&self, word: usize, value: u64) {
        at(word).store(value, Release);
    }

    fn clear(&self, word: usize, words: usize) {
        for word in word..word + words {
            self.store(word, 0);
        }
    }

    fn copy(&self, from: usize, to: usize, words: usize) {
        for n in 0..words {
            self.store(to + n, self.load(from + n));
        }
    }

    fn add(&self, word: usize, value: u64) -> u64 {
        at(word).fetch_add(value, SeqCst)
    }

    fn fence(&self) {
        core::sync::atomic::fence(SeqCst);
    }

    fn frame(&self, word: usize) -> u64 {
        physical(word)
    }

    fn forget(&self, va: u64) {
        let at = if start::boot().is_wide() {
            host::layout().to_x86(va)
        } else {
            Some(va)
        };
        // Without a place in x86's addresses the CPU has nothing of it.
        if let Some(at) = at {
            x86::invlpg(at);
            percpu::me().tops.forgets();
        }
    }

    fn forget_space(&self) {
        // SAFETY: the same tables again. Without bit 63 the tag's entries go.
        unsafe { x86::write_cr3(x86::read_cr3()) };
        percpu::me().tops.forgets();
    }

    fn forget_all(&self) {
        if MEMORY.get().invpcid {
            // SAFETY: the CPU has it.
            return unsafe { x86::invpcid_all() };
        }
        x86::empty_tlb();
    }

    fn use_tables(&self, root: u64, tag: u16, keep: bool) {
        let root = root & ADDRESS;
        let value = if MEMORY.get().tags {
            let keep = percpu::me().tops.is_good(tag) && keep;
            root | u64::from(tag) | u64::from(keep) << 63
        } else {
            root
        };
        // SAFETY: the tables have the monitor's slot, as all have.
        unsafe { x86::write_cr3(value) };
    }

    fn use_for_users(&self, top: Option<(u64, u16)>) {
        let me = percpu::me();
        let tops = &me.tops;
        let Some((root, tag)) = top else {
            tops.values[El::El0 as usize].set(0);
            return;
        };
        let tag = if MEMORY.get().tags { tag } else { 0 };
        let (el0, el1) = (El::El0 as usize, El::El1 as usize);
        tops.values[el1].set(x86::read_cr3());
        tops.values[el0].set(root & ADDRESS | u64::from(tag));
        tops.stale[el1].set(false);
        tops.stale[el0].set(true);
        tops.now.set(el1);
        // It may go on where it was, as behind the fault that this is for.
        if let Some(el) = me.way.level() {
            tops.enter(el);
        }
    }

    fn request(&self, cpus: u64) {
        #[cfg(feature = "checks")]
        crate::checks::held_back::request(cpus);
        #[cfg(not(feature = "checks"))]
        crate::apic::send_set(cpus, crate::apic::REQUEST);
    }

    fn pause(&self) {
        patience::pause_for(|_| true);
    }

    fn pause_for(&self, cpu: usize) {
        patience::pause_for(|other| other as usize == cpu);
    }

    fn is_held(&self, cpu: usize, turns: u32) -> bool {
        patience::is_held(cpu, turns)
    }

    fn gives_up_high(&self) {
        KERNELS_GIVEN_UP.fetch_add(1, Relaxed);
    }

    fn guest_physical(&self, pa: u64) -> u64 {
        start::boot().guest_physical(pa)
    }

    fn is_memory(&self, pa: u64) -> bool {
        guest::ram(pa).is_some()
    }

    fn page(&self, at: u64) -> Option<usize> {
        let m = MEMORY.get();
        let page = (start::boot().arm_physical(at).wrapping_sub(m.ram) / FRAME) as usize;
        (page < m.shape.pages).then_some(page)
    }

    fn address(&self, page: usize) -> u64 {
        MEMORY.get().ram + page as u64 * FRAME
    }

    fn is_plain(&self, pa: u64, len: u64) -> bool {
        guest::is_plain(pa, len)
    }
}
