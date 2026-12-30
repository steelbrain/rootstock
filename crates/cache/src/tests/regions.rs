//! Units with words of several pages.

use super::*;
use unit::{EntryPoint, Made};

use crate::{InRegion, Lines};

/// The first word of the second page.
const SECOND_WORD: u32 = 4096;

/// Of two words, the second of which may be another page's, and it goes on at `target`, in bytes from the first page.
pub(super) fn region(first: u32, word: u32, target: i64) -> Image {
    let mut unit = piece(first, target);
    unit.side[1].word = word;
    unit.used = [first..first + 1, word..word + 1].into_iter().collect();
    Image::new(&unit, &vec![7; 8192]).unwrap()
}

/// For a vCPU whose tables lead to these frames alone.
fn frames<const N: usize>(its: [u64; N]) -> impl Fn(&mut [Asked]) {
    move |pages| {
        for page in pages {
            page.found = its.contains(&page.key.frame).then_some(Mapping::PAGE);
        }
    }
}

/// What the gate of a region asks for, the numbers of runs, and where it leads: open and shut.
fn gate_of(host: u64) -> (Vec<u32>, u64, u64) {
    let mut at = host;
    let mut numbers = Vec::new();
    loop {
        let len = match read::<3>(at) {
            [0x0f, 0xb6, 0x85] if at == host => 3,
            [0x22, 0x85, _] if at != host => 2,
            [0x80, 0xbd, _] if at == host => 2,
            [0x0f, 0x84, _] => {
                let to = i32::from_le_bytes(read(at + 2));
                return (numbers, at + 6, (at + 6).wrapping_add_signed(to.into()));
            }
            other => panic!("{other:x?}"),
        };
        numbers.push(u32::from_le_bytes(read(at + len)) - MARKED);
        at += len + 4 + u64::from(read::<1>(host) == [0x80]);
    }
}

struct Two {
    b: Bench,
    marks: [&'static MarkSet; 3],
    /// The unit of the first page, one elsewhere that goes there, and one of the first page that does.
    quick: Found,
    from: Found,
    beside: Found,
}

const FIRST: Key = key(1, A);
const SECOND: Key = key(2, B);

/// Two pages that vCPU 0 has found, in one run, and what goes to the first one.
fn two() -> Two {
    let (b, marks) = marking_in(bench_of(1 << 16));
    let to_first = A.wrapping_sub(FAR).cast_signed();
    let from = b.place(key(9, FAR), &piece(0, to_first)).unwrap();
    let quick = b.place(FIRST, &piece(0, 32)).unwrap();
    let beside = b.place(FIRST, &piece(8, 0)).unwrap();
    b.place(SECOND, &piece(0, 0)).unwrap();
    let table = b.table();
    assert!(b.cache.link(b.asked(from), quick) && b.cache.enter(table, quick));
    Two {
        b,
        marks,
        quick,
        from,
        beside,
    }
}

impl Two {
    fn place_region(&self, since: Moment) -> Result<UnitId, PlaceError> {
        let image = region(0, SECOND_WORD, 64);
        let pages = [FIRST, SECOND];
        self.b.cache.place_region(&pages, since, &image, &self.b.at)
    }

    /// Where the region is entered, by the lookup table.
    fn way(&self) -> u64 {
        lookup(self.b.table(), A).host
    }

    /// Whether a vCPU would get into the region.
    fn is_open(&self, cpu: usize, way: u64) -> bool {
        let (numbers, ..) = gate_of(way);
        let has = |&number: &u32| self.marks[cpu][number as usize].load(Ordering::SeqCst) != 0;
        numbers.iter().all(has)
    }

    /// Nothing leads to a region any more.
    fn assert_gone(&self) {
        assert_ne!(jump(self.from.host + 3), self.way());
        assert_eq!(self.way(), 0);
        self.b.asked(self.from);
        let inner = self.b.cache.inner.lock();
        let has_none = |page: &Page| page.regions.is_empty();
        assert!(inner.pages.values().all(has_none) && inner.cut_regions.is_empty());
    }
}

#[test]
fn all_that_leads_to_a_word_leads_to_the_region_that_begins_there() {
    let two = two();
    let (b, quick) = (&two.b, two.quick);
    let quick_gate = two.way();
    assert_eq!(gate(quick_gate).0, quick.host);
    two.place_region(b.cache.now()).unwrap();
    let way = two.way();
    assert_ne!(way, quick_gate);
    assert_eq!(jump(two.from.host + 3), way);
    // Both pages are of one run.
    let (numbers, open, shut) = gate_of(way);
    let (.., number) = gate(quick_gate);
    assert_eq!((numbers, shut), (vec![number.unwrap()], quick_gate));
    assert_eq!(read::<4>(open), [0x90, 0x90, 0x90, JMP]);
    // And what comes to it later, from its own page as well.
    let exit = b.asked(two.beside);
    assert!(b.cache.link(exit, quick));
    assert_eq!(jump(two.beside.host + 3), way);
    // Whoever asks gets the unit of the page.
    assert_eq!(b.find(&FIRST, 0), Some(quick));
    assert_eq!(b.follow_in(b.table(), A), Some(quick));
    assert_eq!(b.follow(exit), Some((A, Some(quick))));
    assert_eq!(two.way(), way);
    let has = |word| b.cache.has_region(&FIRST, word);
    assert_eq!([0, 8].map(has), [true, false]);
}

#[test]
fn a_vcpu_that_goes_in_takes_in_every_kind_of_code_that_another_has_written() {
    let two = two();
    let b = &two.b;
    let takes_in = || b.cache.fresh.take_in(2);
    let quick = two.way();
    assert!(takes_in() && !takes_in());

    // Its words have other places in the table than the region's.
    let mut unit = piece(4, 0);
    unit.entries.push(EntryPoint { word: 5, host: 3 });
    let (its, now) = (key(4, 2 * FAR), b.cache.now());
    let placed = b.cache.place(its, now, None, &image(&unit), &b.at);
    assert!(placed.is_ok() && takes_in(), "a unit");
    let ways = [4, 5].map(|word| b.find(&its, word).unwrap());
    takes_in();
    // One in front of it, and one elsewhere.
    for way in ways {
        assert!(b.cache.enter(b.table(), way) && takes_in(), "a gate");
        assert!(b.cache.enter(b.table(), way) && !takes_in(), "no other one");
    }
    two.place_region(b.cache.now()).unwrap();
    assert!(takes_in(), "a region");
    let (.., shut) = gate_of(two.way());
    assert_eq!(shut, quick, "no other gate was made for it");

    b.place(key(5, 3 * FAR), &piece(0, 0)).unwrap();
    b.cache.go_in(2);
    assert!(!takes_in(), "it went in");

    b.cache.drop_frame(4);
    assert!(!takes_in(), "nothing was written");
}

#[cfg(feature = "checks")]
#[test]
fn a_flaw_of_a_regions_gate_is_seen() {
    let two = two();
    let b = &two.b;
    two.place_region(b.cache.now()).unwrap();
    let way = two.way();
    let ctx = b.table().ctx();
    let entries = || (0..4).find_map(|turn| b.cache.look_over_table(ctx, turn));
    let flaw = || b.cache.look_over_all(&b.at);
    assert_eq!((flaw(), entries()), (None, None));
    // It asks for another mark.
    let mut inner = b.cache.inner.lock();
    let area = &mut inner.code[0].area;
    let at = (way - b.at.0) as u32 + 2;
    area.copy(at, &[area.bytes(at, 1)[0].wrapping_add(1)]);
    drop(inner);
    assert!(matches!(flaw(), Some((_, Flaw::Gate { host, .. })) if host == way));
}

#[test]
fn a_region_is_open_to_whoever_has_all_of_its_pages() {
    let two = two();
    let b = &two.b;
    // The same first page, and another one at the address of the second.
    let other = key(3, B);
    b.cache.quiet(1);
    b.cache.go_to(1, SpaceId(6));
    let now = b.cache.now();
    let unit = image(&piece(0, 0));
    b.cache.place(other, now, None, &unit, &b.at).unwrap();
    let find = |key: Key| b.cache.find(1, &key, 0, b.cache.now(), frames([1, 3]));
    assert!(find(FIRST).is_some() && find(other).is_some());
    // The first vCPU has both of its own again.
    let find = |key: Key| b.cache.find(0, &key, 0, b.cache.now(), frames([1, 2, 9]));
    assert!([FIRST, SECOND].map(find).iter().all(Option::is_some));
    b.cache.enter(b.table(), two.quick);
    two.place_region(b.cache.now()).unwrap();
    let way = two.way();
    let (numbers, _, shut) = gate_of(way);
    assert_eq!(numbers.len(), 2);
    assert_eq!(
        [0, 1, 2].map(|cpu| two.is_open(cpu, way)),
        [true, false, false]
    );
    assert_eq!(gate(shut).0, two.quick.host);
    // A TLBI for the second page alone shuts it, and leaves the first.
    b.cache.unmark(None, B..=B);
    assert!(!two.is_open(0, way));
    let (.., number) = gate(shut);
    assert!(two.marks[0][number.unwrap() as usize].load(Ordering::SeqCst) != 0);
    assert!(find(SECOND).is_some() && two.is_open(0, way));
}

#[test]
fn a_region_goes_before_any_of_its_pages_changes() {
    type Act = fn(&Two);
    let acts: [Act; 6] = [
        |two| {
            two.b.cache.drop_frame(2);
        },
        |two| {
            two.b.cache.drop_frame(1);
        },
        |two| {
            let mut inner = two.b.cache.inner.lock();
            two.b.cache.put_to_sleep(&mut inner, SECOND);
        },
        |two| {
            let mut inner = two.b.cache.inner.lock();
            two.b.cache.cut(&mut inner, SECOND, None, Why::Notes);
        },
        // The unit of its first word goes alone.
        |two| {
            let (cache, slot) = (&two.b.cache, two.quick.unit.slot);
            cache.cut(&mut cache.inner.lock(), FIRST, Some(&[slot]), Why::Tagged);
        },
        // Somebody has the first page beside another one, so the second comes to a run of its own.
        |two| {
            let cache = &two.b.cache;
            assert!(cache.find(1, &FIRST, 0, cache.now(), frames([1])).is_some());
            assert_eq!(cache.tally().split[0], 1);
        },
    ];
    for act in acts {
        let two = two();
        two.place_region(two.b.cache.now()).unwrap();
        let taken = two.b.cache.tally().code[0];
        (0..3).for_each(|cpu| two.b.cache.quiet(cpu));
        act(&two);
        two.assert_gone();
        assert_eq!(two.b.cache.tally().code[0], taken, "somebody may be in it");
        (0..3).for_each(|cpu| two.b.cache.quiet(cpu));
        {
            let mut inner = two.b.cache.inner.lock();
            while two.b.cache.reclaim(&mut inner) {}
        }
        assert!(two.b.cache.tally().code[0] < taken);
        // The other pages can have one again when all of them are there.
        two.b.change(1);
        two.b.change(2);
        let placed = two.place_region(two.b.cache.now());
        assert_eq!(placed, Err(PlaceError::Alone));
    }
}

/// The second page is gone, with all that there was in its part. Somebody who finds that it is no longer mapped waits for who may
/// still be in the region.
#[test]
fn a_tlbi_for_a_page_of_a_region_that_went_waits_for_who_is_in_it() {
    const LONE: Key = key(2, A + (1 << 25));
    let (b, _) = marking_in(bench_of(1 << 16));
    b.place(FIRST, &piece(0, 32)).unwrap();
    b.place(LONE, &piece(0, 0)).unwrap();
    let image = region(0, SECOND_WORD, 64);
    let placed = b
        .cache
        .place_region(&[FIRST, LONE], b.cache.now(), &image, &b.at);
    placed.unwrap();
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    b.cache
        .cut(&mut b.cache.inner.lock(), LONE, None, Why::Notes);
    let moment = b.cache.unmark(None, LONE.va_page..=LONE.va_page);
    for cpu in 0..3 {
        assert!(!b.cache.passed(moment));
        b.cache.quiet(cpu);
    }
    assert!(b.cache.passed(moment));
}

#[test]
fn a_region_is_refused_if_one_of_its_pages_changed_since_or_is_not_there() {
    let two = two();
    let b = &two.b;
    let since = b.cache.now();
    b.cache.drop_frame(2);
    assert_eq!(two.place_region(since), Err(PlaceError::Overtaken));
    // Compared since, but nobody has walked there.
    b.cache.compare(2, b.cache.now(), &WORDS);
    assert_eq!(two.place_region(since), Err(PlaceError::Overtaken));
    assert_eq!(two.place_region(b.cache.now()), Err(PlaceError::Alone));
    let taken = b.cache.tally().code[0];
    assert!(b.find(&SECOND, 0).is_some());
    two.place_region(b.cache.now()).unwrap();
    assert!(
        b.cache.tally().code[0] > taken,
        "a refused one gave its memory back"
    );
    // One begins at a word that no other unit does.
    let image = region(3, SECOND_WORD, 0);
    let placed = b
        .cache
        .place_region(&[FIRST, SECOND], b.cache.now(), &image, &b.at);
    assert_eq!(placed, Err(PlaceError::Alone));
}

#[test]
fn a_better_region_takes_the_place_of_one_at_the_same_word() {
    let two = two();
    let b = &two.b;
    two.place_region(b.cache.now()).unwrap();
    let before = two.way();
    two.place_region(b.cache.now()).unwrap();
    let way = two.way();
    assert_ne!(way, before);
    assert_eq!(jump(two.from.host + 3), way);
    assert_eq!(b.cache.inner.lock().pages[&SECOND].regions.len(), 1);
}

/// As a quick unit's does: `vmovdqa` reads a constant behind the code.
#[test]
fn a_regions_code_begins_at_a_multiple_of_16() {
    let two = two();
    two.place_region(two.b.cache.now()).unwrap();
    let (_, open, _) = gate_of(two.way());
    assert_eq!([open, two.quick.host].map(|host| host % 16), [0; 2]);
}

#[test]
fn a_row_of_a_region_is_of_the_page_that_its_word_is_in() {
    let two = two();
    two.place_region(two.b.cache.now()).unwrap();
    let (_, open, _) = gate_of(two.way());
    let rows = [open, open + 3].map(|host| two.b.origin(host).unwrap());
    assert_eq!(
        rows.each_ref().map(|row| (row.key, row.pc)),
        [(FIRST, A), (SECOND, B)]
    );
    assert_eq!(
        rows.each_ref().map(|row| two.b.still(row)),
        [Some(A), Some(B)]
    );
}

/// An interrupt leads out of it, and an ERET to that place into the quick unit: the registers are elsewhere in the region.
#[test]
fn nobody_goes_on_in_the_middle_of_a_region() {
    let two = two();
    let b = &two.b;
    let made = vec![(3, Made::Value(5)), (32, Made::Register { arm: 3, add: 1 })];
    let mut unit = piece(0, 64);
    unit.is_region = true;
    let mut map = RegisterMap {
        x: [Home::Slot; 32],
        v: [Home::Slot; 32],
        made: made.clone(),
    };
    map.x[3] = Home::Made;
    unit.maps = vec![map];
    unit.side.iter_mut().for_each(|row| row.map = MapId(1));
    let refused = |unit: &Unit| Image::new(unit, &vec![7; 8192]).err();
    let mut with_way_in = unit.clone();
    with_way_in.side[1].enter = true;
    assert_eq!(refused(&with_way_in), Some(Malformed::Side));
    unit.side[1].word = SECOND_WORD;
    unit.used = [0..1, SECOND_WORD..SECOND_WORD + 1].into_iter().collect();
    let image = Image::new(&unit, &vec![7; 8192]).unwrap();
    let pages = [FIRST, SECOND];
    let placed = b.cache.place_region(&pages, b.cache.now(), &image, &b.at);
    let (_, open, _) = gate_of(two.way());
    let stop = b.origin(open + 3).unwrap();
    assert_eq!((stop.unit, stop.pc), (placed.unwrap(), B));
    // An interrupt's handler asks for this alone, as it may not take memory for the row.
    for (from, is_region) in [(open, true), (two.quick.host, false)] {
        for host in from..from + 6 {
            let origin = b.origin(host).unwrap();
            // SAFETY: nobody else uses the cache.
            assert_eq!(unsafe { b.cache.is_region(host) }, is_region);
            assert_eq!(origin.region.is_some(), is_region);
        }
    }
    assert_eq!(stop.region, Some(InRegion { first: A, made }));
    // SAFETY: nobody frees units meanwhile.
    assert_eq!(unsafe { b.cache.left_at(&stop) }, None);
}

/// The translator looks for a map among its last ones only.
#[test]
fn two_rows_of_a_region_may_have_the_same_map_twice() {
    let mut unit = piece(0, 64);
    unit.is_region = true;
    let map = |home| RegisterMap {
        x: [home; 32],
        v: [Home::Slot; 32],
        made: Vec::new(),
    };
    unit.maps = vec![map(Home::Reg(3)), map(Home::Reg(3))];
    for (row, number) in unit.side.iter_mut().zip(1..) {
        row.map = MapId(number);
    }
    let again = Image::new(&unit, &vec![7; 8192]).unwrap();
    let again = again.unit().unwrap();
    assert_eq!(again.maps, [map(Home::Reg(3))]);
    assert_eq!(again.side.len(), unit.side.len());
}

#[test]
fn units_end_where_a_region_is_to_be_entered_and_the_other_regions_stay() {
    let two = two();
    let b = &two.b;
    two.place_region(b.cache.now()).unwrap();
    // One unit of the page has 0 and 1, and the other one 8 and 9.
    assert!(b.cache.split_at(&FIRST, 9));
    assert_eq!(b.find(&FIRST, 8), None);
    assert!(b.find(&FIRST, 0).is_some() && b.cache.has_region(&FIRST, 0));
    let splits = || {
        let mut words = Words::NONE;
        b.cache.splits(FIRST.frame, &mut words);
        (0..4096)
            .filter(|&word| words.has(word))
            .collect::<Vec<_>>()
    };
    assert_eq!(splits(), [0, 9], "the region is entered at 0");
    assert!(!b.cache.split_at(&FIRST, 9), "it is so already");
    let is_split = |word| b.cache.is_split(FIRST.frame, word);
    assert!(is_split(9) && !is_split(0) && !is_split(1));
    // The region is entered where the unit goes that has this one.
    b.place(FIRST, &piece(8, 0)).unwrap();
    assert!(b.cache.split_at(&FIRST, 1));
    assert!(!b.cache.has_region(&FIRST, 0));
    assert!(b.find(&FIRST, 0).is_none() && b.find(&FIRST, 8).is_some());
    assert_eq!(splits(), [0, 1, 9]);
    // Other code there has none.
    b.cache.drop_frame(FIRST.frame);
    assert_eq!(splits(), [0, 1, 9]);
    let other = vec![8; PAGE as usize / 4];
    b.cache.compare(FIRST.frame, b.cache.now(), &other);
    assert_eq!(splits(), []);
}

#[test]
fn a_region_that_goes_leads_nowhere() {
    let two = two();
    let b = &two.b;
    let to = b.place(FIRST, &piece(16, 0)).unwrap();
    two.place_region(b.cache.now()).unwrap();
    let (_, open, _) = gate_of(two.way());
    let region = Found {
        host: open,
        ..two.quick
    };
    let exit = b.asked(region);
    assert!(b.cache.link(exit, to));
    assert_eq!(jump(open + 3), to.host);
    let mut inner = b.cache.inner.lock();
    inner.cut_regions(&SECOND);
    b.cache.retire_regions(&mut inner);
    drop(inner);
    assert_eq!(b.asked(region), exit);
}

/// The word that changes is in the second page, and no other unit has it.
#[test]
fn a_region_goes_alone_as_one_of_its_words_changes() {
    let (first, second) = (key(3 * PAGE, A), key(5 * PAGE, B));
    let (b, _) = marking_in(bench_of(1 << 16));
    b.place(first, &piece(0, 32)).unwrap();
    b.place(second, &piece(0, 0)).unwrap();
    let image = region(0, SECOND_WORD + 100, 64);
    let placed = b
        .cache
        .place_region(&[first, second], b.cache.now(), &image, &b.at);
    placed.unwrap();
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    let write = |line: u64, changed: u64| {
        let lines = Lines::of(second.frame + line * 4);
        b.cache.drop_lines(&lines, |from, to| {
            let words = (from / 4..).zip(to);
            words.for_each(|(at, to)| *to = 7 + u32::from(at == changed + second.frame / 4));
            true
        })
    };
    for (line, changed) in [(100, 101), (0, 100), (116, 100)] {
        assert_eq!(write(line, changed), Moment::PAST);
        assert!(b.cache.has_region(&first, 0));
    }
    let moment = write(100, 100);
    assert!(!b.cache.has_region(&first, 0));
    assert!(!b.cache.passed(moment), "somebody may be in it");
    assert!(b.find(&first, 0).is_some() && b.find(&second, 0).is_some());
}

#[test]
fn a_region_has_no_two_pages_at_one_address() {
    // A page that is in another frame now is still known by the one of before, to whoever tells how the code goes.
    let two = two();
    let b = &two.b;
    let again = key(5, B);
    b.place(again, &piece(0, 0)).unwrap();
    let mut unit = piece(0, 64);
    unit.side[1].word = 2 * SECOND_WORD;
    unit.used = vec![
        0..1,
        SECOND_WORD..SECOND_WORD + 1,
        2 * SECOND_WORD..2 * SECOND_WORD + 1,
    ];
    let image = Image::new(&unit, &vec![7; 3 * SECOND_WORD as usize]).unwrap();
    let place = |pages: [Key; 3]| b.cache.place_region(&pages, b.cache.now(), &image, &b.at);
    assert_eq!(place([FIRST, SECOND, again]), Err(PlaceError::Alone));
    // As a translation file has it, where both have the same words.
    assert_eq!(place([FIRST, SECOND, SECOND]), Err(PlaceError::Alone));
    let other = Key {
        ctx: Ctx::EL1,
        ..SECOND
    };
    assert_eq!(place([FIRST, SECOND, other]), Err(PlaceError::Alone));
}

#[test]
fn a_regions_guesses_are_counted_as_they_come_free() {
    let two = two();
    let b = &two.b;
    let mut unit = piece(0, 0);
    unit.side[1].word = SECOND_WORD;
    unit.used = vec![0..1, SECOND_WORD..SECOND_WORD + 1];
    // A jump that is a site, whose lookup is at byte 8.
    unit.code = vec![0x90, 0x90, 0x90, JMP, 0, 0, 0, 0, 0xcc];
    (unit.relocs, unit.exits) = (vec![Reloc::Site { at: 4 }], vec![]);
    let (len, image) = (
        unit.code.len() as u64,
        Image::new(&unit, &vec![7; 8192]).unwrap(),
    );
    let now = b.cache.now();
    b.cache
        .place_region(&[FIRST, SECOND], now, &image, &b.at)
        .unwrap();
    let (_, entry, _) = gate_of(two.way());
    let site = SiteId(entry + len + u64::from(EXIT_CALL));
    let guesses = [(); 3].map(|()| b.cache.guess(site, FAR, &b.at));
    assert!(guesses.iter().any(Option::is_some), "it has one now");
    b.cache.drop_frame(SECOND.frame);
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    let mut inner = b.cache.inner.lock();
    while b.cache.reclaim(&mut inner) {}
    assert_eq!((inner.unfreed, inner.unfreed_notes), ([0; 2], 0));
    let parts: usize = inner.parts.iter().sum();
    assert!(parts <= inner.notes, "{parts} of {}", inner.notes);
}
