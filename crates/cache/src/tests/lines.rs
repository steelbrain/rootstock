//! What a program does to its units by an `ic ivau` for some lines.
use super::*;
use crate::Lines;

const FRAME: u64 = 3 * PAGE;

/// Memory as it was when the units were made, but for some words of the frame.
fn but_for(others: &[u64]) -> impl FnMut(u64, &mut [u32]) -> bool {
    move |from, to| {
        assert_eq!(from % 4, 0, "no word is at {from:#x}");
        for (at, to) in (from / 4..).zip(to) {
            let word = at - FRAME / 4;
            let is_other = others.contains(&word);
            *to = WORDS[(word % (PAGE / 4)) as usize] ^ u32::from(is_other);
        }
        true
    }
}

/// The line that a word of the frame is in.
fn line_of(word: u64) -> Lines {
    Lines::of(FRAME + word * 4)
}

#[test]
fn only_a_unit_goes_that_was_made_from_other_words_in_a_line_that_was_named() {
    let (b, marks) = marking();
    let page = key(FRAME, A);
    // The third has a word in each of the first two lines.
    let words = [0, 8, 15, 32];
    // All jump to the last.
    let units = words.map(|word| b.place(page, &piece(word, 32 * 4)).unwrap());
    let elsewhere = b.place(key(FRAME + PAGE, B), &piece(16, 0)).unwrap();
    assert!(b.cache.link(b.asked(units[0]), units[3]));
    let there = || words.map(|word| b.find(&page, word).is_some());
    let has = || {
        marks[0]
            .iter()
            .filter(|mark| mark.load(Ordering::SeqCst) != 0)
            .count()
    };
    let had = has();

    // The same words, and others in a line that nobody named.
    for (line, others) in [
        (0, &[][..]),
        (16, &[]),
        (0, &[32]),
        (32, &[0, 16, 48]),
        (64, &[64]),
    ] {
        let moment = b.cache.drop_lines(&line_of(line), but_for(others));
        assert_eq!((there(), moment), ([true; 4], Moment::PAST), "{line}");
    }
    assert_eq!((has(), jump(units[0].host + 3)), (had, units[3].host));

    b.cache.drop_lines(&line_of(17), but_for(&[16]));
    assert_eq!(there(), [true, true, false, true]);
    assert_eq!((has(), jump(units[0].host + 3)), (had, units[3].host));
    let mut both = line_of(0);
    assert!(both.add(FRAME + 32 * 4));
    b.cache.drop_lines(&both, but_for(&[1, 33]));
    assert_eq!(there(), [false, true, false, false]);
    assert_eq!(b.find(&key(FRAME + PAGE, B), 16), Some(elsewhere));
    // Nobody can read what is there now.
    b.cache.drop_lines(&line_of(8), |_, _| false);
    assert_eq!(there(), [false; 4]);
}

/// A Linux whose pages have 4 KiB: four of them are in the piece of memory whose lines are gone through together.
#[test]
fn a_unit_of_a_small_page_stays_if_its_words_are_the_same() {
    for start in [0, 1, 3].map(|n| FRAME + n * 0x1000) {
        let b = bench();
        let page = key(frame(start, 1024), A);
        b.place(page, &piece(8, 0)).unwrap();
        let first = (start - FRAME) / 4;
        b.cache.drop_lines(&line_of(first + 8), but_for(&[first]));
        assert!(b.find(&page, 8).is_some(), "{start:#x}");
        b.cache
            .drop_lines(&line_of(first + 8), but_for(&[first + 8]));
        assert_eq!(b.find(&page, 8), None, "{start:#x}");
    }
}

/// As one that goes on behind a branch forwards, or has the function that it calls in it.
#[test]
fn a_unit_goes_whichever_of_its_parts_a_line_has() {
    for word in [0, 32, 64] {
        let b = bench();
        let page = key(FRAME, A);
        let mut unit = piece(0, 0);
        unit.used = [0..2, 32..34, 64..66].into_iter().collect();
        b.place(page, &unit).unwrap();
        b.cache.drop_lines(&line_of(word), but_for(&[word + 1]));
        assert_eq!(b.find(&page, 0), None, "{word}");
    }
}

#[test]
fn a_frame_is_a_programs_own_from_its_line_until_the_kernel_says_that_it_has_other_bytes() {
    let b = bench();
    // The four small pages of the frame, and the ones beside it.
    let has = || [0, 1, 3, 4].map(|n| b.cache.is_written(FRAME + n * 0x1000));
    let write = || _ = b.cache.drop_lines(&line_of(20), |_, _| false);
    assert_eq!(has(), [false; 4]);
    type Drop = fn(&Cache) -> Moment;
    let drops: [(Drop, bool); 5] = [
        (|cache| cache.drop_frame(FRAME), false),
        (|cache| cache.drop_frame(FRAME + 0x3000), false),
        (|cache| cache.drop_frames(0..=u64::MAX), false),
        (|cache| cache.drop_frames(FRAME + PAGE..=u64::MAX), true),
        (|cache| cache.drop_frame(FRAME - PAGE), true),
    ];
    for (n, (drop, stays)) in drops.into_iter().enumerate() {
        write();
        write();
        assert_eq!(has(), [true, true, true, false], "{n}");
        drop(&b.cache);
        assert_eq!(has(), [stays, stays, stays, false], "{n}");
    }
}

#[test]
fn lines_are_of_one_page_and_each_by_itself() {
    let mut lines = Lines::of(FRAME + PAGE - 1);
    assert!([FRAME - 1, FRAME + PAGE].iter().all(|&at| !lines.add(at)));
    let last = PAGE as u32 / 4 - 1;
    assert!(lines.have(FRAME, (last, last + 1)));
    assert!(lines.have(FRAME, (0, last + 1)));
    assert!(!lines.have(FRAME, (0, last - 15)));
    // A page of 4 KiB that is the last of the four.
    assert!(lines.have(FRAME + 0x3000, (1023, 1024)));
    assert!(!lines.have(FRAME + 0x2000, (1023, 1024)));
}

#[test]
fn a_line_is_one_of_a_program_with_small_pages_too() {
    let b = bench();
    let pages = [0, 1, 3].map(|n| key(FRAME + n * 0x1000, A + n * 0x1000));
    // The page is by itself, whatever is in front of it.
    let pages = pages.map(|page| Key {
        va_page: page.va_page & !(PAGE - 1),
        ..page
    });
    for page in pages {
        b.place(page, &piece(4, 0)).unwrap();
    }
    b.cache.drop_lines(&Lines::of(FRAME + 0x1010), |_, _| false);
    assert_eq!(
        pages.map(|page| b.find(&page, 4).is_some()),
        [true, false, true]
    );
}

#[test]
fn a_unit_made_from_a_copy_of_before_the_lines_were_dropped_does_not_come() {
    let b = bench();
    let page = key(FRAME, A);
    let before = b.cache.now();
    b.cache.drop_lines(&line_of(0), but_for(&[]));
    let place = |since| {
        b.cache
            .place(page, since, None, &image(&piece(0, 0)), &b.at)
    };
    assert_eq!(place(before), Err(PlaceError::Overtaken));
    assert!(place(b.cache.now()).is_ok());
}

#[test]
fn who_names_a_line_waits_for_those_in_what_another_one_dropped() {
    let (b, _) = marking();
    let page = key(FRAME, A);
    b.place(page, &piece(0, 0)).unwrap();
    b.place(page, &piece(32, 0)).unwrap();
    assert!(b.cache.find(1, &page, 0, b.cache.now(), all).is_some());
    let first = b.cache.drop_lines(&line_of(0), but_for(&[0]));
    let second = b.cache.drop_lines(&line_of(0), but_for(&[0]));
    assert_eq!(
        [first, second].map(|moment| b.cache.passed(moment)),
        [false; 2]
    );
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    assert!([first, second].iter().all(|&moment| b.cache.passed(moment)));
}

/// The kernel named the whole page, and before anybody compared it, a program writes to one line.
#[test]
fn a_page_that_sleeps_loses_what_a_line_changed_as_well() {
    let b = bench();
    let page = key(FRAME, A);
    let words = [0, 32];
    for word in words {
        b.place(page, &piece(word, 0)).unwrap();
    }
    b.cache.drop_frame(FRAME);
    let since = b.cache.now();
    b.cache.drop_lines(&line_of(32), but_for(&[32]));
    assert_eq!(words.map(|word| b.find(&page, word).is_some()), [false; 2]);
    b.cache.compare(FRAME, since, &WORDS);
    assert_eq!(
        words.map(|word| b.find(&page, word).is_some()),
        [true, false]
    );
}

/// Words that nobody has made anything of may be others too, and no unit says so. A digest that stayed would have the next units kept under
/// it.
#[test]
fn the_digest_that_a_page_had_or_left_behind_goes_with_any_of_its_lines() {
    let b = bench();
    let page = key(FRAME, A);
    let place = || {
        let (since, digest) = (b.cache.now(), Some(PageDigest(1)));
        let unit = image(&piece(0, 0));
        b.cache.place(page, since, digest, &unit, &b.at).unwrap();
        assert_eq!(b.cache.digest(&page), digest);
    };
    place();
    b.cache.drop_lines(&line_of(64), but_for(&[]));
    assert_eq!(
        (b.find(&page, 0).is_some(), b.cache.digest(&page)),
        (true, None)
    );
    b.cache.drop_lines(&line_of(0), but_for(&[0]));
    place();
    b.cache.make_room(&key(0, A), 0, 0, &mut || false);
    assert_eq!(
        (b.cache.tally().pages, b.cache.digest(&page)),
        (0, Some(PageDigest(1)))
    );
    b.cache.drop_lines(&line_of(64), but_for(&[]));
    assert_eq!(b.cache.digest(&page), None);
}
