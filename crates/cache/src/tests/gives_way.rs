//! What works its way through many units lets others have the cache's lock in between. What it has read before may be something else
//! then: a slot another page's, a page at another address, or gone and there again. Here others do that each time, or at each time in turn.

use core::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::lock::others::acting;

/// The frame that a page's units are of, in the tests that need one.
const FRAME: u64 = 2;

fn words_with(changed: &[usize]) -> Vec<u32> {
    let mut words = WORDS.to_vec();
    changed.iter().for_each(|&word| words[word] = 9);
    words
}

/// What another vCPU does with a frame while its pages are dropped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Do {
    /// It needs the frame at an address below all others. A page that sleeps moves there, behind the back of whoever drops them in order.
    Come,
    /// The same, and it compares the frame, finds that nothing has changed, and goes there.
    Compare,
    /// The same, and makes another unit there.
    Make,
}

#[test]
fn a_page_that_moves_behind_whoever_drops_its_frame_keeps_no_old_code() {
    let has_moved = Cell::new(0);
    for (with_marks, frames, act) in [false, true].into_iter().flat_map(|with_marks| {
        let all = [FRAME..=FRAME, FRAME - 1..=FRAME + 1].into_iter();
        all.flat_map(move |frames| {
            [Do::Come, Do::Compare, Do::Make].map(|act| (with_marks, frames.clone(), act))
        })
    }) {
        for at in 0.. {
            let b: &'static Bench = Box::leak(Box::new(if with_marks {
                marking_in(bench_of(1 << 14)).0
            } else {
                bench_of(1 << 14)
            }));
            let quiet = move || (0..2).for_each(|cpu| b.cache.quiet(cpu));
            let of_frame = [0, 1, 2, 3].map(|n| key(FRAME, B + n * PAGE));
            let others = [key(FRAME - 1, B), key(FRAME + 1, B)];
            for key in of_frame.into_iter().chain(others) {
                b.place(key, &piece(0, 0)).unwrap();
            }
            // So many lead to the first one that they aren't cut in one go.
            for n in 0..3 * LINKS_AT_ONCE as u64 {
                let from = key(100 + n, 4 * B + n * PAGE);
                let to = of_frame[0].va_page.wrapping_sub(from.va_page);
                let unit = b.place(from, &piece(0, to.cast_signed())).unwrap();
                b.cache
                    .link(b.asked(unit), b.find(&of_frame[0], 0).unwrap());
            }
            for key in &of_frame[1..3] {
                b.cache.put_to_sleep(&mut b.cache.inner.lock(), *key);
            }
            quiet();

            let new = key(FRAME, A);
            let left = Rc::new(Cell::new(at));
            let now = left.clone();
            let others_do = move || {
                now.set(now.get() - 1);
                if now.get() != -1 {
                    return;
                }
                quiet();
                let find = |word| b.cache.find(1, &new, word, b.cache.now(), all);
                find(0);
                if act != Do::Come {
                    b.cache.compare(FRAME, b.cache.now(), &WORDS);
                    find(0).unwrap();
                }
                if act == Do::Make {
                    let unit = image(&piece(8, 0));
                    let placed = b.cache.place(new, b.cache.now(), None, &unit, &b.at);
                    placed.unwrap();
                    find(8).unwrap();
                }
            };
            acting(others_do, || b.cache.drop_frames(frames.clone()));
            let of = (with_marks, &frames, act, at);
            has_moved.set(has_moved.get() + b.cache.tally().taken_over);
            let all_found = |word| {
                let mut its = of_frame.into_iter().chain([new]);
                its.any(|key| b.find(&key, word).is_some())
            };
            if act == Do::Come {
                assert!(!all_found(0), "nobody has compared them: {of:?}");
            }
            // The words do change now. A look at a page may have moved another one, so there is none in between.
            b.cache.drop_frame(FRAME);
            assert!(!all_found(0) && !all_found(8), "{of:?}");
            b.cache
                .compare(FRAME, b.cache.now(), &words_with(&[0, 1, 8, 9]));
            assert!(!all_found(0) && !all_found(8), "{of:?}");
            #[cfg(not(feature = "orders"))]
            b.cache.assert_books(&b.at);
            if left.get() >= 0 {
                assert!(at > 3, "it gave way {at} times");
                break;
            }
        }
    }
    assert!(has_moved.get() > 0);
}

#[test]
fn a_unit_that_gets_the_slot_of_one_in_the_way_of_a_long_piece_stays() {
    const LEN: u32 = 4096;
    // Each has 64 bytes, and what is free behind them is no piece of that length.
    const UNITS: u64 = 200;
    let b: &'static Bench = Box::leak(Box::new(bench_of(1 << 14)));
    for n in 1..=UNITS {
        b.place(key(n, A), &piece(0, 0)).unwrap();
    }
    let new: Rc<RefCell<Vec<Key>>> = Rc::default();
    let its = new.clone();
    let others_do = move || {
        // The one placed last of those that are still to go, as they go in the order of their places.
        let old = (1..=UNITS).rev().find(|&n| {
            let slot = b.find(&key(n, A), 0).map(|found| found.unit.slot);
            slot.is_some_and(|slot| {
                let at = b.cache.inner.lock().placed.of(slot).at;
                at < LEN
            })
        });
        let Some(old) = old else { return };
        let slot = b.find(&key(old, A), 0).unwrap().unit.slot;
        b.change(old);
        let key = key(1000 + old, A);
        if let Ok(found) = b.place(key, &piece(0, 0)) {
            assert_eq!(found.unit.slot, slot, "the last to be free");
            its.borrow_mut().push(key);
        }
    };
    acting(others_do, || {
        b.cache.make_room(&key(0, A), LEN, 0, &mut || false)
    });
    let new = new.borrow();
    assert!(!new.is_empty());
    for key in new.iter() {
        assert!(b.find(key, 0).is_some(), "{key:x?} of {}", new.len());
    }
    #[cfg(not(feature = "orders"))]
    b.cache.assert_books(&b.at);
}

#[test]
fn a_search_for_changed_units_drops_all_of_them_though_others_get_their_slots() {
    const PAGES: u64 = 400;
    let b: &'static Bench = Box::leak(Box::new(bench_of(1 << 16)));
    for n in 0..PAGES {
        for word in [0, 8] {
            b.place(key(n, A), &piece(word, 0)).unwrap();
        }
    }
    let has_changed = |frame: u64| frame < PAGES && frame.is_multiple_of(2);
    let mut left = (0..PAGES).filter(move |&frame| has_changed(frame));
    let new = Rc::new(Cell::new(0));
    let count = new.clone();
    // Of a page that is to go one unit goes ahead, and the next page as a whole.
    let others_do = move || {
        if let Some(frame) = left.next() {
            b.cache.drop_frame(frame);
            b.cache.compare(frame, b.cache.now(), &words_with(&[8]));
        }
        if let Some(frame) = left.next() {
            b.change(frame);
        }
        count.set(count.get() + 1);
        b.place(key(PAGES + count.get(), A), &piece(0, 0)).unwrap();
    };
    acting(others_do, || {
        b.cache.drop_changed(|key, _, to| {
            to.fill(if has_changed(key.frame) { 9 } else { WORDS[0] });
            true
        })
    });
    assert!(new.get() > PAGES / 4);
    for frame in 0..PAGES {
        for word in [0, 8] {
            let is_there = b.find(&key(frame, A), word).is_some();
            assert_eq!(is_there, !has_changed(frame), "{frame}, {word}");
        }
    }
    #[cfg(not(feature = "orders"))]
    b.cache.assert_books(&b.at);
}

/// Has a page in the place of another one with all of its slots, at the same address, and the other one with a single unit again.
fn swap(b: &Bench, [old, new]: [Key; 2], units: &[Unit]) {
    let slots = |key: &Key| {
        let inner = b.cache.inner.lock();
        let mut slots = slots_of(&inner.pages[key].starts);
        slots.sort_unstable();
        slots
    };
    let had = slots(&old);
    b.change(old.frame);
    units
        .iter()
        .for_each(|unit| _ = b.place(new, unit).unwrap());
    assert_eq!(slots(&new), had);
    b.place(old, &units[0]).unwrap();
}

#[test]
fn what_is_found_for_a_page_without_the_lock_is_linked_only_if_it_still_stands() {
    let [page, other] = [key(1, A), key(2, B)];
    // The unit leads to the first word of the other page, and the next one that is made of its frame to the third.
    let to = |word: i64| piece(0, (B - A) as i64 + 4 * word);
    for case in 0..5 {
        let b: &'static Bench = Box::leak(Box::new(bench_of(1 << 14)));
        let there = b.place(other, &piece(0, 0)).unwrap();
        let from = b.place(page, &to(0)).unwrap();
        let mut is_first = true;
        let others_do = move || {
            if !core::mem::take(&mut is_first) {
                return;
            }
            match case {
                0 => {}
                // What it leads to goes, and another unit gets its place.
                1 => {
                    b.change(other.frame);
                    let new = b.place(other, &piece(2, 0)).unwrap();
                    assert_eq!(new.unit.slot, there.unit.slot);
                }
                2 => drop(b.cache.unmark(None, B..=B)),
                // The page itself goes, and another unit gets its place, which leads elsewhere.
                3 => {
                    b.change(page.frame);
                    let new = b.place(page, &to(2)).unwrap();
                    assert_eq!(new.unit.slot, from.unit.slot);
                }
                // Somebody has linked it.
                _ => assert!(b.cache.link(b.asked(from), b.find(&other, 0).unwrap())),
            }
        };
        acting(others_do, || b.cache.link_page(&page));
        if matches!(case, 0 | 4) {
            assert_eq!(jump(from.host + 3), there.host);
        } else {
            // The one that is there now.
            b.asked(b.find(&page, 0).unwrap());
        }
        #[cfg(not(feature = "orders"))]
        b.cache.assert_books(&b.at);
    }
}

#[test]
fn units_that_get_the_slots_of_a_page_that_is_linked_lead_to_nothing_of_it() {
    const UNITS: u32 = 100;
    let b: &'static Bench = Box::leak(Box::new(bench_of(1 << 14)));
    let [old, new] = [1, 9].map(|frame| key(frame, A));
    // Each leads to the first.
    let units: Vec<Unit> = (0..UNITS).map(|n| piece(2 * n, 0)).collect();
    for unit in &units {
        b.place(old, unit).unwrap();
    }
    let mut is_new = true;
    let others_do = move || {
        if core::mem::take(&mut is_new) {
            swap(b, [old, new], &units);
        }
    };
    acting(others_do, || b.cache.link_page(&old));
    for n in 0..UNITS {
        let unit = b.find(&new, 2 * n).unwrap();
        b.asked(unit);
    }
    #[cfg(not(feature = "orders"))]
    b.cache.assert_books(&b.at);
}
