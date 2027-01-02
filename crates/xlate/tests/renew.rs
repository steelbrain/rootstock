//! A page's units made once more with what is known of its branches: [`runtime::renew`].

use by_hand::Translator;
use cache::Image;
use cache::store::{Identity, InMemory, Kept, PageDigest, Room};
use runtime::renew::{Page, Renewed, is_worth, renew};
use runtime::{Hints, NoPeek, Peek, Translate};
use state::{Features, Plan};
use unit::{Ctx, Malformed, Unit, Words};

const NOP: u32 = 0xd503_201f;
const RET: u32 = 0xd65f_03c0;
/// The page has other code behind these.
const CODE: [u32; 7] = [
    0xeb01_001f, // cmp x0, x1
    0x5400_0060, // b.eq to 4
    0x9100_0442, // add x2, x2, #1
    0x9100_0463, // add x3, x3, #1
    0x9100_0484, // add x4, x4, #1
    0x9100_04a5, // add x5, x5, #1
    RET,
];

fn page(code: &[u32]) -> Vec<u32> {
    let mut words = vec![NOP; 4096];
    words[..code.len()].copy_from_slice(code);
    words
}

fn only(words: &[u32]) -> Words {
    let mut all = Words::NONE;
    words.iter().for_each(|&word| all.add(word));
    all
}

fn translator() -> Translator {
    Translator::new(Plan::new(Features::default()))
}

fn open(file: &InMemory) -> Kept<'_> {
    let identity = Identity {
        units: 1,
        settings: 1,
        cpu: 0,
        guest: 0,
    };
    Kept::open(file, identity, Room::of(1 << 24))
}

/// Has a unit made that begins at `entry`, and kept.
fn keep(
    kept: &Kept<'_>,
    words: &[u32],
    entry: u32,
    ends: &[u32],
    peek: &mut dyn Peek,
) -> Result<Image, Malformed> {
    let mut unit = Unit::default();
    let hints = Hints {
        ends: &only(ends),
        ..Hints::NONE
    };
    assert!(translator().translate(words, entry, Ctx(0), &hints, peek, &mut unit));
    let image = Image::new(&unit, words)?;
    kept.add(PageDigest::of(words), Ctx(0), entry, &image);
    Ok(image)
}

fn again(kept: &Kept<'_>, words: &[u32], ways: [&[u32]; 2]) -> Renewed {
    let page = Page {
        words,
        va_page: 0x40_0000,
        ctx: Ctx(0),
        tagged: &[],
        ways: &ways.map(only),
    };
    let digest = PageDigest::of(words);
    renew(kept, digest, &page, &mut translator(), &mut || ())
}

#[test]
fn a_page_made_again_has_its_entries_and_what_never_ran_behind_the_rest() {
    let words = page(&CODE);
    let file = InMemory::new(1 << 24);
    let kept = open(&file);
    keep(&kept, &words, 5, &[], &mut NoPeek).unwrap();
    // It ends where the other one begins.
    let old = keep(&kept, &words, 0, &[5], &mut NoPeek).unwrap();
    assert!(!old.uses(5));
    for ways in [[&[][..], &[]], [&[1], &[1]], [&[100], &[]]] {
        assert_eq!(again(&kept, &words, ways), Renewed::Same);
    }
    assert_eq!(again(&kept, &words, [&[], &[1]]), Renewed::Units(2));
    assert_eq!(again(&kept, &words, [&[], &[1]]), Renewed::Same);
    // The file has a page's units as one, and they are made again from that as well.
    let is_right = |kept: &Kept<'_>| {
        let unit = |word| kept.unit(PageDigest::of(&words), Ctx(0), word, &words);
        assert!([0, 4, 5].iter().all(|&word| unit(word).is_some()));
        let side = unit(0).unwrap().unit().unwrap().side;
        let at = |word| side.iter().position(|row| row.word == word).unwrap();
        assert!(at(4) < at(2), "{side:?}");
        assert_eq!(side.iter().filter(|row| row.word == 5).count(), 1);
    };
    let new = kept.unit(PageDigest::of(&words), Ctx(0), 0, &words);
    assert!(!new.unwrap().uses(5));
    assert!(kept.save() && kept.save());
    let next = open(&file);
    is_right(&next);
    assert_eq!(again(&next, &words, [&[1], &[1]]), Renewed::Same);
    let written = file.written();
    assert_eq!(again(&next, &words, [&[], &[1]]), Renewed::Same);
    assert!(next.save() && next.save());
    assert_eq!(file.written(), written, "the same units go there once");
    assert_eq!(again(&next, &words, [&[1], &[]]), Renewed::Units(2));
    assert_eq!(again(&next, &words, [&[], &[1]]), Renewed::Units(2));
    assert!(next.save() && next.save());
    is_right(&open(&file));
}

#[test]
fn a_loop_made_again_is_whole_whoever_began_in_its_middle() {
    // sub x0, x0, #1; cbz x1, to the ret; add x2, x2, #1; cbnz x0, to 0; ret
    let words = page(&[0xd100_0400, 0xb400_0061, 0x9100_0442, 0xb5ff_ffa0, RET]);
    let file = InMemory::new(1 << 24);
    let kept = open(&file);
    keep(&kept, &words, 2, &[], &mut NoPeek).unwrap();
    let old = keep(&kept, &words, 0, &[2], &mut NoPeek).unwrap();
    assert!(!old.uses(2) && !old.uses(3));
    assert_eq!(again(&kept, &words, [&[1], &[]]), Renewed::Units(2));
    let unit = |word| kept.unit(PageDigest::of(&words), Ctx(0), word, &words);
    let new = unit(0).unwrap();
    assert!((0..4).all(|word| new.uses(word)));
    let exits = new.unit().unwrap().exits;
    assert!(!exits.iter().any(|exit| exit.target < 4 * 4), "{exits:?}");
    // Its middle is entered still.
    assert!(unit(2).unwrap().entry(2).is_some());
}

#[test]
fn a_page_whose_switch_has_its_table_elsewhere_stays_what_it_was() {
    // cmp w0, #2; b.hi to 9; adr x1, TABLE; ldrsw x2, [x1, w0, uxtw #2]; add x1, x1, x2; br x1; ret; ret; ret; ret
    let code = |table: u32| {
        page(&[
            0x7100_081f,
            0x5400_0108,
            0x1000_0001 | (table - 2) << 5,
            0xb8a0_5822,
            0x8b02_0021,
            0xd61f_0020,
            RET,
            RET,
            RET,
            RET,
        ])
    };
    for (table, renewed) in [(100, Renewed::Units(1)), (5000, Renewed::Outside)] {
        let mut words = code(table);
        let to = [6, 7, 8].map(|word: u32| (4 * word).wrapping_sub(4 * table));
        if let Some(there) = words.get_mut(table as usize..) {
            there[..3].copy_from_slice(&to);
        }
        let mut peek = |at: i64, bytes: &mut [u8]| {
            let from = (at - 4 * i64::from(table)) as usize;
            let all: Vec<u8> = to.iter().flat_map(|to| to.to_le_bytes()).collect();
            all.get(from..from + bytes.len())
                .map(|from| bytes.copy_from_slice(from))
                .is_some()
        };
        let file = InMemory::new(1 << 24);
        let kept = open(&file);
        let old = keep(&kept, &words, 0, &[], &mut peek).unwrap();
        assert!(old.uses(7), "the switch was found");
        assert_eq!(again(&kept, &words, [&[], &[1]]), renewed, "{table}");
        let now = kept.unit(PageDigest::of(&words), Ctx(0), 0, &words);
        assert!(now.unwrap().uses(7));
    }
}

#[test]
fn a_page_that_learns_way_by_way_is_made_again_a_few_times_only() {
    let makes = |step: usize| {
        let numbers: Vec<u32> = (0..=900).step_by(step).collect();
        let worth = numbers.windows(2).filter(|ways| is_worth(ways[0], ways[1]));
        worth.count()
    };
    assert_eq!([1, 100, 900].map(makes), [10, 4, 1]);
}

/// Each time takes a hundred cycles or more, and no interrupt is looked for meanwhile.
#[cfg(debug_assertions)]
#[test]
fn a_page_made_again_has_what_is_kept_of_its_units_unpacked_a_few_times() {
    use std::sync::atomic::Ordering::Relaxed;
    const UNITS: u32 = 64;
    const LEN: u32 = CODE.len() as u32;
    let words = page(&CODE.repeat(UNITS as usize));
    let file = InMemory::new(1 << 24);
    let kept = open(&file);
    let (begin, branches): (Vec<u32>, Vec<u32>) =
        (0..UNITS).map(|n| (n * LEN, n * LEN + 1)).unzip();
    for &word in &begin {
        keep(&kept, &words, word, &[], &mut NoPeek).unwrap();
    }
    let before = image::UNPACKED.load(Relaxed);
    let made = again(&kept, &words, [&[], &branches]);
    assert_eq!(made, Renewed::Units(UNITS as usize));
    let each = (image::UNPACKED.load(Relaxed) - before) / u64::from(UNITS);
    println!("{each} times for each unit");
    assert!(each <= 32, "{each} times for each unit");
}
