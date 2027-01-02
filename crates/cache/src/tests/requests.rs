//! How much memory is asked for in one piece. In the monitor nobody can refuse most of it, so what grows with the guest must not be
//! copied into one list.
use std::alloc::{GlobalAlloc, Layout, System};

use super::*;

struct Watched;

std::thread_local!(
    static LARGEST: Cell<usize> = const { Cell::new(0) }
);

fn note(len: usize) {
    // A thread that ends asks too.
    let _ = LARGEST.try_with(|largest| largest.set(largest.get().max(len)));
}

// SAFETY: the system's does it all.
unsafe impl GlobalAlloc for Watched {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: as the caller says.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: as the caller says.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, len: usize) -> *mut u8 {
        note(len);
        // SAFETY: as the caller says.
        unsafe { System.realloc(block, layout, len) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        // SAFETY: as the caller says.
        unsafe { System.dealloc(block, layout) };
    }
}

#[global_allocator]
static WATCHED: Watched = Watched;

/// The most bytes that this thread asks for at once meanwhile.
fn largest(what: impl FnOnce()) -> usize {
    LARGEST.set(0);
    what();
    LARGEST.get()
}

/// Whoever asks for less finds it wherever a single frame is free.
const FRAME: usize = 4096;

#[test]
fn a_unit_that_ever_so_many_exits_lead_to_is_cut_without_a_list_of_them() {
    const PAGES: u64 = 100;
    const EACH: u32 = 200;
    let (b, _) = marking_in(bench_of(8 << 20));
    let to = b.place(key(1, A), &piece(0, 0)).unwrap();
    for page in 1..=PAGES {
        let at = A + page * PAGE;
        for n in 0..EACH {
            let word = 8 * n;
            let from = b.place(
                key(1 + page, at),
                &piece(word, A.wrapping_sub(at).cast_signed()),
            );
            assert!(b.cache.link(b.asked(from.unwrap()), to));
        }
        b.cache.quiet(0);
        b.cache.quiet(1);
    }
    let mut inner = b.cache.inner.lock();
    let many = |inner: &Inner| {
        let mut links = inner.linked_to(to.unit.slot);
        core::iter::from_fn(|| inner.next_linked(&mut links)).count()
    };
    assert_eq!(many(&inner), PAGES as usize * EACH as usize);
    let moments = &b.cache.moments;
    let straight = largest(|| while !inner.straighten(&key(1, A), true, &mut 64, moments) {});
    let cut = largest(|| inner.cut_links(0, to.unit.slot, None));
    assert_eq!(many(&inner), 0);
    assert!(
        straight < FRAME && cut < FRAME,
        "{straight} and {cut} bytes"
    );
}

#[test]
fn frames_that_are_given_back_are_forgotten_without_a_list_of_them() {
    let b = bench();
    b.place(key(7, A), &piece(0, 0)).unwrap();
    let mut inner = b.cache.inner.lock();
    for frame in 0..20_000 {
        inner.tagged.get_or_insert_with(frame, || vec![1]);
    }
    let asked = largest(|| inner.forget(&(0..=u64::MAX)));
    // Those of the frame that still has a page stay.
    assert_eq!(inner.tagged.len(), 1);
    assert!(asked < FRAME, "{asked} bytes");
}
