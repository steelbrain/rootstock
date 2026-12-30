//! The monitor's memory by name: whole frames, and Rust's allocator on top of them.
//!
//! Frames are known by guest-physical address. [`reach`] gives the address to use one at: the same
//! number on the VMM's page tables, in the window for our own memory on ours. A large allocation is a block of frames, or if there is none
//! as large, single ones that lie [`apart`]: its [`parts`] say where it is.
use crate::apart;
use crate::frames::{FRAME, Frames};
use crate::lock::Lock;
use crate::sizes::{self, CLASSES};
use crate::slabs::Slabs;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Whoever has pieces of [`apart`] locked may take this, and never the other way round.
pub(crate) static FRAMES: Lock<Frames> = Lock::new(Frames::EMPTY);
/// What to add to a guest-physical address of our own memory.
static OWN: AtomicU64 = AtomicU64::new(0);

/// Where guest-physical `at`, of our own memory, can be read and written now.
pub(crate) fn reach(at: u64) -> *mut u8 {
    (OWN.load(Relaxed) + at) as *mut u8
}

/// The guest-physical address of something in our own memory that lies in one frame. What may be larger has [`parts`].
pub(crate) fn physical(at: *const u8) -> u64 {
    assert!(apart::page(at as u64).is_none(), "its frames lie apart");
    of_block(at)
}

/// The same of a block, however large.
fn of_block(at: *const u8) -> u64 {
    at as u64 - OWN.load(Relaxed)
}

/// The page tables changed: our own memory is at `own` now.
pub(crate) fn moved(own: u64) {
    OWN.store(own, Relaxed);
}

/// # Safety
/// The span is the monitor's alone, and [`reach`] works on it.
pub(crate) unsafe fn init(span: abi::Span) {
    let table = span.at.next_multiple_of(FRAME);
    let end = (span.at + span.len) / FRAME * FRAME;
    let len = Slabs::table_len((end - table) / FRAME);
    let start = table + len.next_multiple_of(FRAME);
    for slabs in &HEAP.small {
        // SAFETY: the table lies before the frames, and has room for more than there are.
        unsafe { slabs.lock().init(start, table) };
    }
    // SAFETY: the caller's.
    *FRAMES.lock() = unsafe { Frames::new(start, end, reach) };
}

/// Frames left.
pub(crate) fn left() -> u64 {
    FRAMES.lock().left()
}

/// Frames left, how many were at the least, and how many the largest block has now.
pub(crate) fn stands() -> [u64; 3] {
    let frames = FRAMES.lock();
    [frames.left(), frames.least(), frames.largest()]
}

/// The guest-physical addresses of `len` bytes of an allocation, from its first on, in as few parts as they lie in.
pub(crate) fn parts(at: *const u8, len: u64) -> impl Iterator<Item = (u64, u64)> {
    let first = apart::page(at as u64);
    assert!(
        first.is_none() || (at as u64).is_multiple_of(FRAME),
        "not its first byte"
    );
    let mut from = 0;
    core::iter::from_fn(move || {
        let left = len.checked_sub(from).filter(|left| *left != 0)?;
        let Some(first) = first else {
            from = len;
            return Some((of_block(at), len));
        };
        let begins = apart::frame(first + from / FRAME);
        let mut its = FRAME;
        while its < left && apart::frame(first + (from + its) / FRAME) == begins + its {
            its += FRAME;
        }
        from += its;
        Some((begins, its.min(left)))
    })
}

/// 2^`order` frames, zeroed.
pub(crate) fn zeroed(order: usize) -> Option<u64> {
    begun(order, 1 << order)
}

/// 2^`order` frames, of which the first so many are zeroed. The others are as they were: the host gives memory as it is touched.
pub(crate) fn begun(order: usize, zeroed: usize) -> Option<u64> {
    assert!(zeroed <= 1 << order, "more frames than there are");
    let at = FRAMES.lock().take(order, reach)?;
    // SAFETY: the frames are ours since the line above, and there are as many.
    unsafe { reach(at).write_bytes(0, FRAME as usize * zeroed) };
    Some(at)
}

/// So many zeroed frames in a row, for good, and more than any block has if need be.
pub(crate) fn zeroed_row(frames: u64) -> Option<u64> {
    let at = FRAMES.lock().take_row(frames, reach)?;
    // SAFETY: the frames are ours since the line above, and there are as many.
    unsafe { reach(at).write_bytes(0, (FRAME * frames) as usize) };
    Some(at)
}

/// Small blocks come in a few [`sizes`]. Anything larger is whole frames.
struct Heap {
    small: [Lock<Slabs>; CLASSES],
}

#[global_allocator]
static HEAP: Heap = Heap {
    small: {
        let mut small = [const { Lock::new(Slabs::new(16)) }; CLASSES];
        let mut class = 0;
        while class < small.len() {
            small[class] = Lock::new(Slabs::new(sizes::size(class) as u64));
            class += 1;
        }
        small
    },
};

/// Which of the small sizes serves the layout; none: whole frames.
fn class(l: Layout) -> Option<usize> {
    sizes::class(l.size(), l.align())
}

fn pages(l: Layout) -> u64 {
    (l.size() as u64).div_ceil(FRAME)
}

/// Blocks of a power of two, though what is over is lost. Given back at once it would go to small ones, which stay for long, and in the end no
/// large block is left: `frames` has a test for that.
fn order(l: Layout) -> usize {
    pages(l).next_power_of_two().ilog2() as usize
}

impl Heap {
    /// Memory for the layout. `None`: there is none.
    fn block(&self, l: Layout) -> Option<*mut u8> {
        let Some(class) = class(l) else {
            if l.align() as u64 > FRAME {
                return None;
            }
            let block = || Some(reach(FRAMES.lock().take(order(l), reach)?));
            let joined = || apart::take(pages(l));
            return if apart::is_first() {
                joined().or_else(block)
            } else {
                block().or_else(joined)
            };
        };
        let mut small = self.small[class].lock();
        let block = small.take(reach).or_else(|| {
            let (run, least) = (small.order(), small.least());
            let (at, order) = {
                let mut frames = FRAMES.lock();
                let many = frames.take(run, reach).map(|at| (at, run));
                many.or_else(|| Some((frames.take(least, reach)?, least)))?
            };
            // SAFETY: the frames were just taken.
            unsafe { small.add(at, order, reach) };
            small.take(reach)
        });
        drop(small);
        // The larger ones of these sizes take several frames.
        let joined = || (l.size() as u64 > FRAME).then(|| apart::take(pages(l)))?;
        block.map(reach).or_else(joined)
    }
}

// SAFETY: a block is free or with one caller, never both; its size covers the layout's size, and it is aligned as
// `sizes` says, or to a frame.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        self.block(l).unwrap_or_else(|| {
            // With no lock held, as it may not come back.
            apart::has_none();
            null_mut()
        })
    }

    unsafe fn dealloc(&self, block: *mut u8, l: Layout) {
        if l.size() as u64 > FRAME
            && let Some(first) = apart::page(block as u64)
        {
            return apart::give(first, pages(l));
        }
        let at = of_block(block);
        let Some(class) = class(l) else {
            FRAMES.lock().give(at, order(l), reach);
            return;
        };
        // SAFETY: the caller gives the block back, and it was one of this size.
        let empty = unsafe { self.small[class].lock().give(at, reach) };
        if let Some((slab, order)) = empty {
            FRAMES.lock().give(slab, order, reach);
        }
    }
}
