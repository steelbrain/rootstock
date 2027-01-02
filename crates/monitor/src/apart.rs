//! The [large pieces](crate::joined) of the [heap](crate::heap) whose frames lie apart, on this machine: where they are mapped, whose TLBs
//! are emptied, and when. The monitor for arm64 hosts has the same heap without any.
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use regret::Bound;

use crate::frames::FRAME;
use crate::heap::{FRAMES, reach, zeroed};
use crate::joined::{self, Flushes, Pieces};
use crate::layout::{self, LARGE};
use crate::lock::Lock;
use crate::paging::{self, DATA};
use crate::{apic, patience, percpu, start, x86};

static JOINED: Lock<Pieces> = Lock::new(Pieces::NONE);
static FLUSHES: Flushes<{ abi::MAX_CPUS as usize }> = Flushes::new();
/// Where the pieces are mapped. Before we are on our own page tables, there are none: this is far from every address.
static WINDOW: AtomicU64 = AtomicU64::new(NOWHERE);
const NOWHERE: u64 = 1 << 63;

/// In seconds, for other vCPUs to come by: longer than a full host has made anybody wait. Then one of them never will, and that is a mistake of ours.
const MOST: u64 = 100;

/// We are on our own page tables: the window is where `l` says.
pub(crate) fn moved(l: &layout::Layout) {
    WINDOW.store(l.joined, Relaxed);
}

/// Makes the page tables of the window for joined pieces, under the table `bare`.
pub(crate) fn make(l: &layout::Layout, bare: u64) -> Result<(), paging::Error> {
    let some = |order| zeroed(order).ok_or(paging::Error::Memory);
    let (tables, first) = (some(0)?, some(joined::TABLES.ilog2() as usize)?);
    for n in 0..joined::PAGES * FRAME / LARGE {
        let va = l.joined + n * LARGE;
        if n < joined::TABLES {
            // SAFETY: the tables are new, and the window is the monitor's alone.
            unsafe { paging::hang(bare, va, first + n * FRAME)? };
        } else {
            // SAFETY: the same.
            unsafe { paging::lead_to(bare, va)? };
        }
    }
    // SAFETY: they are new, and only `Pieces` writes to them from now on.
    *JOINED.lock() = unsafe { Pieces::new(tables, first, reach) };
    BARE.store(bare, Relaxed);
    Ok(())
}

/// The top-level table that `make` had, whose lower ones all others have too.
static BARE: AtomicU64 = AtomicU64::new(0);

/// Has every vCPU find `table` as the window's `n`th. No TLB has anything of what it is for: nothing was there.
fn hang(n: u64, table: u64) {
    let va = WINDOW.load(Relaxed) + n * LARGE;
    // SAFETY: the table is new and empty, and `make` has made all above it, so this takes no frame. Whoever calls has the pieces locked, so
    // nobody else changes these tables now.
    let hung = unsafe { paging::hang(BARE.load(Relaxed), va, table) };
    assert!(
        hung.is_ok(),
        "the window of single frames has a table there"
    );
}

/// The first page of a joined piece, or nothing if it is a block of frames.
pub(crate) fn page(at: u64) -> Option<u64> {
    let page = at.wrapping_sub(WINDOW.load(Relaxed)) / FRAME;
    (page < joined::PAGES).then_some(page)
}

/// So many frames one behind the other, where there is no such block. `None`: there are not as many.
///
/// It may wait until all other vCPUs have emptied their TLBs, and whoever calls may hold any lock but those of the pieces and the frames. Nobody
/// waits for this one in turn without doing that: every wait for a vCPU or a lock is made of [turns](patience::pause_for_unknown), and
/// each some turns [empties the TLB](flush), here too, so several may wait at once. Translated code and sleep end at the interrupt
/// that asks for it, and one that has stopped for the VMM is [away](away). An interrupt for this vCPU, or a wish of the VMM's that it stops, is
/// noted meanwhile, and attended to behind this.
pub(crate) fn take(count: u64) -> Option<*mut u8> {
    if WINDOW.load(Relaxed) == NOWHERE {
        return None;
    }
    let mut waits = None;
    loop {
        let (first, is_full) = {
            let mut pieces = JOINED.lock();
            let mut frames = FRAMES.lock();
            let first = pieces.take(count, DATA, &mut frames, reach, hang);
            regret::filled(Bound::Joined, pieces.used(), joined::PAGES);
            for (told, now) in TOLD
                .iter()
                .zip([frames.left(), pieces.used(), pieces.waiting()])
            {
                told.store(now, Relaxed);
            }
            // Of memory there is as much as there is. What waits is addresses.
            (first, frames.left() < count || pieces.waiting() == 0)
        };
        if let (Some((since, _)), true) = (waits, first.is_some() || is_full) {
            waited(since);
        }
        if let Some(first) = first {
            regret::thrown(Bound::Joined, count);
            return Some((WINDOW.load(Relaxed) + first * FRAME) as *mut u8);
        }
        if is_full {
            return None;
        }
        // What waits may be enough. Every other vCPU comes by, whatever it does or waits for, but the host may let one stand for seconds, or a
        // device of the VMM's. Most of who asks here can't do without. What can waits no longer than it may keep its vCPU.
        let now = x86::rdtsc();
        let until = now + start::boot().tsc_hz * MOST;
        let (since, until) = *waits.get_or_insert((now, until));
        if now >= until {
            waited(since);
            return None;
        }
        settle(true);
        patience::pause_for_unknown();
    }
}

/// The guest-physical address of the frame that is mapped at a page of the window.
pub(crate) fn frame(page: u64) -> u64 {
    JOINED.lock().frame(page, reach)
}

/// Takes back what [`take`] gave.
pub(crate) fn give(first: u64, count: u64) {
    {
        let mut pieces = JOINED.lock();
        pieces.give(first, count, &mut FRAMES.lock(), reach);
    }
    settle(false);
}

/// Has the addresses for others that are in no TLB any more, and has the vCPUs empty theirs for the rest if there is much, or if somebody needs it.
fn settle(mut is_needed: bool) {
    let mut is_asked = false;
    loop {
        flush();
        if !JOINED.lock().settle(&FLUSHES, is_needed, reach) {
            break;
        }
        // One vCPU alone has it at once.
        (is_asked, is_needed) = (true, false);
    }
    if is_asked {
        apic::send_others(apic::REQUEST);
    }
}

/// This vCPU is on our page tables from now on, and may use joined pieces.
pub(crate) fn come() {
    FLUSHES.come(percpu::me().number as usize, x86::empty_tlb);
}

/// Does `run`, in which this vCPU stands for as long as the VMM likes and uses no joined piece. Others may need addresses before they can stop too.
pub(crate) fn away(run: impl FnOnce()) {
    FLUSHES.leave(percpu::me().number as usize);
    run();
    come();
}

/// Empties this vCPU's TLB if addresses of joined pieces wait for that. Any moment will do. Whether it did.
#[inline(always)]
pub(crate) fn flush() -> bool {
    FLUSHES.pass(percpu::me().number as usize, x86::empty_tlb)
}

/// The same, and has the addresses for others if this was the last one. For whoever is about to enter translated code, and in a sleep.
#[inline(always)]
pub(crate) fn pass() {
    #[cold]
    fn passed() {
        settle(false);
    }
    if flush() {
        passed();
    }
}

/// As it was when a large piece was last asked for in single frames: those left, those in use as such pieces, and the pages whose addresses wait.
static TOLD: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// For the message of a crash.
pub(crate) fn told() -> [u64; 3] {
    TOLD.each_ref().map(|told| told.load(Relaxed))
}

/// How often somebody had to wait for addresses, and for how many cycles at most, since the last [`stands`].
static WAITED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn waited(since: u64) {
    WAITED[0].fetch_add(1, Relaxed);
    WAITED[1].fetch_max(x86::rdtsc().saturating_sub(since), Relaxed);
}

/// For the line of each [`minute`](crate::minute): the frames in use as such pieces, how often somebody waited for addresses since the last
/// time, and for how many cycles at most.
pub(crate) fn stands() -> [u64; 3] {
    let [often, longest] = WAITED.each_ref().map(|waited| waited.swap(0, Relaxed));
    [JOINED.lock().used(), often, longest]
}

/// Whether a large piece is to be joined though there may be a block for it. With `checks` every third one is: a heap is rarely so full in a test. Not in
/// the self-tests, which have one for this alone: others count the interrupts that they get, and to give such a piece back takes some.
#[cfg(feature = "checks")]
pub(crate) fn is_first() -> bool {
    static ASKED: AtomicU64 = AtomicU64::new(0);
    let is_there = WINDOW.load(Relaxed) != NOWHERE;
    is_there && !start::is_selftest() && ASKED.fetch_add(1, Relaxed) % 3 == 2
}
#[cfg(not(feature = "checks"))]
pub(crate) const fn is_first() -> bool {
    false
}

/// From here on the heap has no block of more than 32 KiB, as after hours of a full desktop, so whatever is larger is joined. Takes a 16th of what is left.
#[cfg(feature = "checks")]
pub(crate) fn crumble() {
    /// Of a block of 2^this frames the first one stays taken, and the others make blocks of 1, 2, 4 and 8.
    const ORDER: usize = 4;
    let mut frames = FRAMES.lock();
    for order in (ORDER..=frames.largest().max(1).ilog2() as usize).rev() {
        while let Some(at) = frames.take(order, reach) {
            for block in 0..1 << (order - ORDER) {
                let first = at + (block << ORDER) * FRAME;
                for order in 0..ORDER {
                    frames.give(first + (FRAME << order), order, reach);
                }
            }
        }
    }
}

/// Runs this while the heap has half its frames, but no two of them in one block. Nobody else may ask for memory meanwhile.
#[cfg(feature = "selftest")]
pub(crate) fn in_crumbs(run: impl FnOnce()) {
    /// Each frame of a list has the address of the next one, and the last one 0.
    fn give(mut at: u64) {
        while at != 0 {
            // SAFETY: a frame of the list, which is ours.
            let next = unsafe { reach(at).cast::<u64>().read() };
            FRAMES.lock().give(at, 0, reach);
            at = next;
        }
    }
    let mut lists = [0; 2];
    while let Some(at) = zeroed(0) {
        let list = &mut lists[(at / FRAME % 2) as usize];
        // SAFETY: the frame was just taken.
        unsafe { reach(at).cast::<u64>().write(*list) };
        *list = at;
    }
    give(lists[0]);
    run();
    give(lists[1]);
}
