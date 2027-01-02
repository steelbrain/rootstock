//! What units cost all others in a full cache, above all those that need more room in one piece than there is.
use super::*;
use crate::pages::REFUSED;

/// For the code of EL0: a hundred times less than a machine's.
const AREA: usize = 16 << 20;
/// For each page, at words that lie as far from each other.
const UNITS: u64 = 17;
const APART: u32 = 24;
const CPUS: usize = 8;

struct Random(u64);

impl Random {
    fn below(&mut self, most: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % most
    }

    fn word(&mut self) -> u32 {
        self.below(UNITS) as u32 * APART
    }

    /// The bytes of a unit, as most are.
    fn len(&mut self) -> usize {
        200 << self.below(4) | self.below(200) as usize
    }
}

/// A page of code, with others between it and the next.
const fn page(n: u64) -> Key {
    key(n + 1, (n + 1) << 19)
}

/// Each page is one program's.
fn own(pages: &mut [Asked]) {
    for page in pages {
        page.found = Some(Mapping::PAGE);
    }
}

/// A call for a unit, and what was done for it.
struct Call {
    /// The bytes that it needed.
    len: u64,
    /// How often there was no room.
    tries: u32,
    /// And how often of these for its code.
    for_code: u32,
    /// The longest call of the cache.
    longest: Duration,
}

struct Full {
    b: Bench,
    pages: AtomicU64,
}

impl Full {
    /// Full for so long that as many units have gone as there is room for. A vCPU without work makes room ahead, as there mostly is one.
    fn new() -> Full {
        let [user, kernel] = levels(AREA, 4096);
        let at = At(user.code.run(0));
        let marks = (0..CPUS).map(|_| marks()).collect();
        let cache = Cache::new_for(user, kernel, CPUS, 16, Waits::SPINNING).marking(marks);
        let full = Full {
            b: Bench { cache, at },
            pages: AtomicU64::new(1),
        };
        let mut random = full.come(0);
        while full.gone() < 20_000 {
            full.call(0, &mut random);
            while full.b.cache.make_room_ahead() {
                full.b.cache.quiet(0);
            }
        }
        // As when the last programs have ended.
        let all = SpaceId(0)..=SpaceId(u32::from(u16::MAX));
        full.b.cache.forget(None, all, EVERYWHERE);
        full.b.cache.quiet(0);
        full
    }

    fn come(&self, cpu: usize) -> Random {
        self.b.cache.quiet(cpu);
        self.b.cache.go_to(cpu, SpaceId(5));
        Random(0x9e37_79b9_7f4a_7c15 ^ (cpu as u64) << 40)
    }

    /// The units that have gone for the code of others. A whole tally goes through all there is.
    fn gone(&self) -> u64 {
        self.b.cache.inner.lock().gone[Why::Code as usize]
    }

    /// One of the pages that are there or were, as each word of a page is wanted at another time, or a new one.
    fn page(&self, random: &mut Random) -> Key {
        let pages = &self.pages;
        page(match random.below(UNITS) {
            0 => pages.fetch_add(1, Ordering::Relaxed),
            _ => random.below(pages.load(Ordering::Relaxed)),
        })
    }

    /// A vCPU comes to some word, and there may be a unit already.
    fn call(&self, cpu: usize, random: &mut Random) -> Option<Call> {
        let cache = &self.b.cache;
        let (key, word) = (self.page(random), random.word());
        let found = cache.find(cpu, &key, word, cache.now(), own);
        found.is_none().then(|| {
            let to = page(random.below(self.pages.load(Ordering::Relaxed))).pc(random.word());
            let unit = piece(word, to.wrapping_sub(key.va_page).cast_signed());
            let call = self.place(cpu, key, unit, random.len());
            cache.link_page(&key);
            call
        })
    }

    /// The first unit of a new page, which is long.
    fn large(&self, cpu: usize, len: usize) -> Call {
        let new = self.pages.fetch_add(1, Ordering::Relaxed);
        self.place(cpu, page(new), piece(0, 0), len)
    }

    fn place(&self, cpu: usize, key: Key, mut unit: Unit, len: usize) -> Call {
        let cache = &self.b.cache;
        unit.code.resize(len, 0x90);
        let image = image(&unit);
        let mut call = Call {
            len: len as u64,
            tries: 0,
            for_code: 0,
            longest: Duration::ZERO,
        };
        loop {
            let since = Instant::now();
            let placed = cache.place(key, cache.now(), None, &image, &self.b.at);
            call.longest = call.longest.max(since.elapsed());
            let missing = match placed {
                Ok(_) => return call,
                Err(PlaceError::Later) => continue,
                Err(PlaceError::Full(missing)) => missing,
                Err(error) => panic!("{error:?}"),
            };
            let since = Instant::now();
            let moment = cache.make_room(&key, missing, call.tries, &mut || false);
            call.longest = call.longest.max(since.elapsed());
            call.tries += 1;
            call.for_code += u32::from(missing > 0);
            while !cache.passed(moment) {
                cache.quiet(cpu);
                std::thread::yield_now();
            }
        }
    }
}

/// `../watch-cases` reads this.
fn say(what: &str, (longest, place): (Duration, Option<&core::panic::Location<'_>>)) {
    let place = place.map_or_else(Default::default, |place| std::format!("{place}"));
    std::println!("longest {what}: {longest:?}, from {place}");
}

#[test]
fn a_large_unit_throws_out_little_more_than_it_needs() {
    let full = Full::new();
    let cache = &full.b.cache;
    cache.inner.watch.start();
    for len in [16, 64, 256].map(|kib: usize| kib << 10) {
        let (before, mut asked, mut tries) = (cache.tally(), 0, 0);
        for _ in 0..20 {
            let call = full.large(0, len);
            tries = tries.max(call.tries);
            asked += call.len;
            while cache.make_room_ahead() {
                cache.quiet(0);
            }
        }
        let now = cache.tally();
        let went = before.code[0] + asked - now.code[0];
        let units = now.gone_for_code - before.gone_for_code;
        std::println!(
            "20 units of {len} bytes: {units} went of {}, {went} bytes, in {tries} tries at most",
            before.units
        );
        // What goes ahead of need is among it.
        assert!(went < 2 * asked, "{went} bytes went for {asked}");
        assert!(tries <= 2, "{tries} tries for {len} bytes");
    }
    let (held, _) = cache.inner.watch.stop();
    say("hold of the lock for one vCPU", held);
    // And the log of every minute has it.
    let (room, tally) = (cache.room(), cache.tally());
    assert!((80..=100).contains(&room.code[0]), "{room:?}");
    assert_eq!(room.gone, [tally.gone_for_notes, tally.gone_for_code]);
}

/// Whether the room is too small, or what is in it only grows old: the first has the same units made again and again.
#[test]
fn units_that_come_back_after_they_went_for_room_are_counted() {
    let full = Full::new();
    let cache = &full.b.cache;
    let first = full.pages.load(Ordering::Relaxed);
    let place =
        |n: u64| (0..4).for_each(|word| _ = full.place(0, page(first + n), piece(word, 0), 64));
    let before = cache.room();
    (0..4_000).for_each(place);
    let new = cache.room();
    let went: u64 = new
        .gone
        .iter()
        .zip(before.gone)
        .map(|(new, old)| new - old)
        .sum();
    assert!(went > 4_000, "{before:?} {new:?}");
    assert_eq!(new.back, before.back, "none of these was there");
    // The first of them went long ago, by the oldest page or by the stretch that they lay in.
    let is_there = |n: &u64| cache.inner.lock().pages.contains_key(&page(first + n));
    let gone: Vec<u64> = (0..100).filter(|n| !is_there(n)).collect();
    assert!(gone.len() > 50, "{} went", gone.len());
    gone.iter().copied().for_each(place);
    let back = cache.room().back - new.back;
    assert_eq!(back, 4 * gone.len() as u64);
}

/// Otherwise a program that begins elsewhere looks like one that the room is too small for: its code is made for the new address in any case.
#[test]
fn a_page_that_comes_at_another_address_has_not_come_back() {
    let full = Full::new();
    let cache = &full.b.cache;
    let first = full.pages.load(Ordering::Relaxed);
    let place = |key: Key| (0..4).for_each(|word| _ = full.place(0, key, piece(word, 0), 64));
    (0..4_000).for_each(|n| place(page(first + n)));
    let is_there = |n: &u64| cache.inner.lock().pages.contains_key(&page(first + n));
    let gone: Vec<u64> = (0..100).filter(|n| !is_there(n)).collect();
    let before = cache.room().back;
    for &n in &gone {
        let key = page(first + n);
        place(Key {
            va_page: key.va_page ^ 1 << 20,
            ..key
        });
    }
    assert!(gone.len() > 50, "{} went", gone.len());
    assert_eq!(cache.room().back, before);
}

/// Who reads the log is to know how far the count of those that came back may be off.
#[test]
fn what_went_and_is_forgotten_is_counted() {
    let full = Full::new();
    let cache = &full.b.cache;
    let first = full.pages.load(Ordering::Relaxed);
    // The second time each page is one at another address, whose debt takes the place of the first one's.
    for (n, moved) in (0..4_000).flat_map(|n| [(n, 0), (n, 1 << 20)]) {
        let key = page(first + n);
        let key = Key {
            va_page: key.va_page ^ moved,
            ..key
        };
        (0..4).for_each(|word| _ = full.place(0, key, piece(word, 0), 64));
    }
    let now = cache.room();
    let inner = cache.inner.lock();
    let owed = |owed: u32| u64::from(owed);
    let known: u64 = inner.made_room.values().map(|gone| owed(gone.owed)).sum();
    let lacking: u64 = inner.pages.values().map(|page| owed(page.owed)).sum();
    let went: u64 = now.gone.iter().sum();
    assert_eq!(went, now.back + now.forgotten + known + lacking);
    let (forgotten, most) = (now.forgotten, inner.most_remembered());
    std::println!("{forgotten} of {went} are forgotten, with {most} pages at most");
    assert!(forgotten > 1_000, "{forgotten} are forgotten");
}

// Only there is a clock.
#[cfg(target_arch = "x86_64")]
#[test]
fn it_is_told_how_long_somebody_was_at_something_at_the_longest() {
    let b = bench();
    let clock = locks::clock();
    b.cache.took(Took::Room, clock - 1_000_000);
    b.cache.took(Took::Room, clock);
    let (longest, until) = b.cache.longest(Took::Room);
    assert!(longest >= 990_000 && until >= clock, "{longest} {until}");
    assert_eq!(b.cache.longest(Took::Room).0, 0, "it has begun anew");
    assert_eq!(b.cache.longest(Took::Code).0, 0);
}

/// To make room all vCPUs have to let go, and whoever needs it waits for them. What old pages leave is mostly too short for a unit
/// that is a little longer than most. But of what lies in the way much is still in use.
#[test]
fn room_is_made_for_several_units_while_somebody_waits_for_some_and_else_for_one() {
    const LEN: u32 = 6 << 10;
    let full = Full::new();
    let cache = &full.b.cache;
    while full.large(0, LEN as usize / 2).for_code == 0 {}
    // The one before may have left enough.
    let went = |n: u64| {
        let before = cache.inner.lock().swept[0];
        let free = cache.make_room(&page(1 << 20 | n), LEN, 0, &mut || false);
        (cache.inner.lock().swept[0].abs_diff(before), free)
    };
    let (alone, free) = went(0);
    assert!(!cache.passed(free));
    let (beside, _) = went(1);
    std::println!("{alone} bytes for a unit, and {beside} while it waits");
    assert!((LEN..16 << 10).contains(&alone));
    assert!(beside >= 32 << 10);
}

/// The file's unit of a whole page is entered at hundreds of words, each by a gate that is not in its own memory. In a start of macOS such units went for one
/// of those within a second of coming, and came again, for as long as there was little room.
#[test]
fn a_large_unit_doesnt_go_for_the_places_of_its_gates() {
    const WORDS: u32 = 400;
    let (b, _) = marking_in(bench_of(AREA));
    let sized = |mut unit: Unit, len: usize| {
        unit.code.resize(len, 0x90);
        unit
    };
    let short = || sized(piece(0, 0), 2 << 10);
    for n in 0..AREA as u64 >> 12 {
        b.place(page(n), &short()).unwrap();
    }
    // Some are free again, in between.
    for n in (0..AREA as u64 >> 12).step_by(40) {
        b.change(page(n).frame);
    }
    b.cache.quiet(0);
    b.cache.quiet(1);
    b.cache.free();
    let large = page(1 << 20);
    b.place(large, &sized(all_entries(0, WORDS), 64 << 10))
        .unwrap();
    let table = b.cache.table(EL0).unwrap();
    let blocks = || {
        let inner = b.cache.inner.lock();
        let slot = inner.pages.get(&large).map(|page| page.starts[0].slot);
        slot.map_or(0, |slot| inner.blocks(0, slot).count())
    };
    for word in 0..WORDS {
        let found = b.find(&large, word).unwrap();
        b.cache.enter(table, found);
    }
    assert!(blocks() > 100, "{} blocks", blocks());
    let mut n = 1 << 21;
    while b.place(page(n), &short()).is_ok() {
        n += 1;
    }
    // A tenth of all goes, which was there before it.
    for n in 0..(AREA as u64 / 10) >> 15 {
        let its = page(1 << 22 | n);
        while let Err(PlaceError::Full(len)) = b.place(its, &sized(piece(0, 0), 32 << 10)) {
            b.cache.make_room(&its, len, 0, &mut || false);
            b.cache.quiet(0);
            b.cache.quiet(1);
        }
    }
    assert!(b.cache.tally().gone_for_code > 100);
    assert!(b.find(&large, 0).is_some(), "it went");
}

/// Where all want room, each step of one waits for a step of every other.
#[test]
#[cfg(all(target_arch = "x86_64", not(feature = "orders")))]
fn a_vcpu_that_waits_long_for_each_page_that_goes_may_stop_after_a_few() {
    let full = Full::new();
    let cache = &full.b.cache;
    let before = cache.tally().pages;
    let others_take = || {
        let since = locks::clock();
        while locks::clock() - since < LONG / 2 {
            std::hint::spin_loop();
        }
    };
    crate::lock::others::acting(others_take, || {
        cache.make_room(&page(1 << 20), 0, 3, &mut || true)
    });
    let went = before - cache.tally().pages;
    assert!(
        (1..=STEPS_ENOUGH as u64).contains(&went),
        "{went} pages went"
    );
}

/// With 4 GiB a 64th is thousands of pages, and the vCPU takes no interrupt before it is done.
#[test]
fn a_vcpu_that_is_called_makes_room_a_few_pages_at_a_time_and_gets_all_of_it() {
    /// The tries for which an eighth of this small room goes, more than a few pages.
    const EIGHTH: u32 = 3;
    let full = Full::new();
    let cache = &full.b.cache;
    let pages = || cache.tally().pages;
    let went = |is_called: bool| {
        let before = pages();
        cache.make_room(&page(1 << 20), 0, EIGHTH, &mut || is_called);
        before - pages()
    };
    let parts: Vec<_> = std::iter::repeat_with(|| went(true))
        .take_while(|&went| went > 0)
        .collect();
    std::println!(
        "{} pages in {} parts",
        parts.iter().sum::<u64>(),
        parts.len()
    );
    assert!(parts.len() > 2, "one part has all of it");
    assert!(parts.iter().all(|&went| went <= PAGES_AT_LEAST as u64));
    assert_eq!(went(false), 0, "there was enough");
}

/// As a program begins on several vCPUs, whose first page has a long unit.
#[test]
fn for_one_long_unit_one_piece_is_cleared_however_many_ask() {
    const LEN: u32 = 48 << 10;
    let full = Full::new();
    let cache = &full.b.cache;
    while full.large(0, LEN as usize).for_code == 0 {}
    let key = page(1 << 20);
    let ask = || (cache.make_room(&key, LEN, 0, &mut || false), full.gone());
    let first = ask();
    assert!(!cache.passed(first.0));
    assert!((0..5).all(|_| ask() == first));
    (0..CPUS).for_each(|cpu| cache.quiet(cpu));
    cache.free();
    // Nobody has come for it, so it is still there.
    assert_eq!(ask(), (Moment::PAST, first.1));
}

/// Others wait for the lock each time, and what lies in the way of one unit is of nearly as many pages as units.
#[test]
fn what_went_for_a_large_unit_is_freed_with_few_takes_of_the_lock() {
    const LEN: usize = 64 << 10;
    let full = Full::new();
    let cache = &full.b.cache;
    let mut unit = piece(0, 0);
    unit.code.resize(LEN, 0x90);
    let image = image(&unit);
    let place = |key| cache.place(key, cache.now(), None, &image, &full.b.at);
    let (key, missing) = loop {
        let key = page(full.pages.fetch_add(1, Ordering::Relaxed));
        match place(key) {
            Ok(_) | Err(PlaceError::Later) => cache.quiet(0),
            Err(PlaceError::Full(missing @ 1..)) => break (key, missing),
            Err(error) => panic!("{error:?}"),
        }
    };
    let before = full.gone();
    let moment = cache.make_room(&key, missing, 0, &mut || false);
    let went = full.gone() - before;
    while !cache.passed(moment) {
        cache.quiet(0);
    }
    let first = cache.inner.watch.times();
    while let Err(error) = place(key) {
        assert!(matches!(error, PlaceError::Later), "{error:?}");
    }
    let times = cache.inner.watch.times() - first;
    std::println!("{went} units went, and the lock was taken {times} times to place one");
    assert!(went > 20, "{went} units went");
    assert!(times < went / 4, "{times} times for {went} units");
}

#[test]
fn eight_vcpus_throw_out_no_more_than_they_place() {
    let full = Full::new();
    let (cache, before) = (&full.b.cache, full.b.cache.tally());
    cache.inner.watch.start();
    let calls: Vec<Call> = std::thread::scope(|scope| {
        let vcpu = |cpu| {
            let full = &full;
            scope.spawn(move || {
                let mut random = full.come(cpu);
                let mut calls = Vec::new();
                for turn in 1..=2000 {
                    full.b.cache.quiet(cpu);
                    calls.extend(match turn % 100 {
                        0 => Some(full.large(cpu, 32 << 10 << random.below(3))),
                        _ => full.call(cpu, &mut random),
                    });
                }
                full.b.cache.away(cpu);
                calls
            })
        };
        let vcpus: Vec<_> = (0..CPUS).map(vcpu).collect();
        let calls = vcpus.into_iter().map(|vcpu| vcpu.join().unwrap());
        calls.flatten().collect()
    });
    let (held, waited) = cache.inner.watch.stop();
    let now = cache.tally();
    let asked: u64 = calls.iter().map(|call| call.len).sum();
    let went = before.code[0] + asked - now.code[0];
    let [for_len, largest] = now.largest_go;
    let tries = calls.iter().map(|call| call.tries).max().unwrap();
    let for_code = calls.iter().map(|call| call.for_code).max().unwrap();
    let longest = calls.iter().map(|call| call.longest).max().unwrap();
    std::println!(
        "bytes gone for each placed: {:.2}",
        went as f64 / asked as f64
    );
    std::println!("bytes gone for one call: {largest}, of {for_len} bytes");
    std::println!(
        "tries for one unit: {tries}, {for_code} for its code, longest call of the cache: {longest:?}"
    );
    say("hold of the lock for eight", held);
    say("wait for the lock", waited);
    #[cfg(feature = "counts")]
    {
        let mut waits: Vec<_> = regret::locks::told().collect();
        waits.sort_unstable_by_key(|its| core::cmp::Reverse(its.cycles));
        for its in waits.iter().take(12) {
            let [here, holder] = [its.here, its.holder].map(|at| at.map(|at| std::format!("{at}")));
            std::println!(
                "{} waits, {} cycles, {} at most: {here:?} for {holder:?}",
                its.times,
                its.cycles,
                its.longest
            );
        }
    }
    assert!(went < 2 * asked, "{went} bytes went for {asked}");
    // One is enough, as what it makes is held for it, unless another vCPU has a unit of the same page and length placed there meanwhile.
    // For what is kept about units nothing is held.
    assert!(for_code <= 2, "{for_code} tries for the code of one unit");
    // A 64th of all goes if there is less than that.
    let most = 2 * (AREA as u64 >> BITE).max(for_len);
    assert!(
        largest <= most,
        "{largest} bytes went at once for {for_len}"
    );
}

/// On a loaded machine whoever made room may come back for it long after it is free.
#[test]
fn room_is_there_for_whoever_made_it_however_late_it_comes() {
    const LEN: u32 = 128 << 10;
    let full = Full::new();
    let (cache, gate) = (&full.b.cache, std::sync::Barrier::new(CPUS));
    std::thread::scope(|scope| {
        for cpu in 0..CPUS {
            let (full, gate) = (&full, &gate);
            scope.spawn(move || {
                let mut random = full.come(cpu);
                let mut unit = piece(0, 0);
                unit.code.resize(LEN as usize, 0x90);
                let image = image(&unit);
                let place = |its| cache.place(its, cache.now(), None, &image, &full.b.at);
                gate.wait();
                // Until there is no room.
                let (its, len) = loop {
                    let its = page(full.pages.fetch_add(1, Ordering::Relaxed));
                    if let Err(PlaceError::Full(len @ 1..)) = place(its) {
                        break (its, len);
                    }
                };
                let moment = cache.make_room(&its, len, 0, &mut || false);
                while !cache.passed(moment) {
                    cache.quiet(cpu);
                    std::thread::yield_now();
                }
                cache.free();
                cache.away(cpu);
                gate.wait();
                if cpu == 0 {
                    // Another one asks for as much as all of them did, in small pieces.
                    let mut asked = 0;
                    cache.quiet(0);
                    while asked < 2 * CPUS as u64 * u64::from(LEN) {
                        asked += full.call(0, &mut random).map_or(0, |call| call.len);
                    }
                    cache.away(0);
                }
                gate.wait();
                assert!(
                    place(its).is_ok(),
                    "vCPU {cpu} found its room taken: {:?}",
                    place(its)
                );
                cache.away(cpu);
            });
        }
    });
}

#[test]
fn room_that_nobody_comes_for_is_there_for_others() {
    const LEN: u32 = 64 << 10;
    let b = bench_of(4 * LEN as usize);
    let unit = |len: u32| {
        let mut unit = piece(0, 0);
        unit.code.resize(len as usize, 0x90);
        unit
    };
    b.cache.quiet(0);
    for turn in 0..100 {
        // More than there is, each for a page that never gets a unit.
        for page in 1..=20 {
            b.cache.make_room(&key(page, B), LEN, 0, &mut || false);
            b.cache.quiet(0);
        }
        for (page, len) in [(21, LEN), (22, 2 * LEN), (23, 64), (24, 3 * LEN)] {
            let its = key(page + 10 * turn, A);
            let mut tries = 0;
            while let Err(error) = b.place(its, &unit(len)) {
                let PlaceError::Full(len) = error else {
                    panic!("{error:?}");
                };
                b.cache.make_room(&its, len, tries, &mut || false);
                b.cache.quiet(0);
                tries += 1;
            }
            assert!(tries <= 2, "{tries} tries for {len} bytes");
        }
    }
}

#[test]
fn what_others_free_meanwhile_is_not_thrown_out_once_more() {
    let full = Full::new();
    let (cache, done) = (&full.b.cache, AtomicBool::new(false));
    let before = full.gone();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                cache.quiet(0);
                cache.free();
            }
        });
        cache.make_room(&key(0, A), 0, 0, &mut || false);
        done.store(true, Ordering::Relaxed);
    });
    let (went, all) = (full.gone() - before, cache.tally().units);
    assert!(went > 0 && went < all / 32, "{went} units of {all} went");
}

/// Each time some of a page's units go it gets a new list of its entries, and the old one waits until every vCPU has been quiet. A
/// program's page can have an entry for each word, and its units lie next to each other as they were made one after the other.
#[test]
fn units_of_a_page_that_go_at_once_leave_one_list_of_its_entries() {
    const ALL: u32 = PAGE as u32 / 4;
    const ITS: Key = Key {
        frame: 0,
        va_page: A,
        ctx: Ctx::POINTS,
    };
    type Act = fn(&Cache);
    let cases: [(&str, Act); 4] = [
        ("room", |c| {
            c.make_room(&ITS, 64 << 10, 0, &mut || false);
        }),
        ("other words", |c| {
            let mut words = WORDS;
            words[..1000].fill(8);
            c.drop_frame(0);
            assert!(c.compare(0, c.now(), &words));
        }),
        ("all may be others", |c| {
            c.drop_changed(|_, from, to| {
                for (word, to) in (from..).zip(to) {
                    *to = if word < 1000 { 8 } else { 7 };
                }
                true
            });
        }),
        ("a breakpoint", |c| {
            c.break_at(0, [Some(ITS.pc(401)), None, None, None, None, None]);
        }),
    ];
    for (what, act) in cases {
        let b = bench_of(192 << 10);
        b.cache.quiet(0);
        for word in 0..ALL {
            let mut unit = piece(word.min(ALL - 2), 0);
            if what == "a breakpoint" {
                // From each word of a run on to its end.
                let end = (word + 1)
                    .next_multiple_of(800)
                    .min(ALL)
                    .max(word.min(ALL - 2) + 2);
                unit.used = core::iter::once(word.min(ALL - 2)..end).collect();
            }
            if b.place(ITS, &unit).is_err() {
                break;
            }
        }
        let list = |inner: &Inner| inner.pages[&ITS].starts.bytes();
        let inner = b.cache.inner.lock();
        let (before, units, waits) = (list(&inner), inner.units, inner.old_bytes);
        drop(inner);
        act(&b.cache);
        let inner = b.cache.inner.lock();
        let live = |slot: u32| inner.placed[slot].is_live();
        let went = units
            - (0..inner.placed.len() as u32)
                .filter(|&slot| live(slot))
                .count();
        let waits = inner.old_bytes - waits;
        std::println!(
            "{what}: {went} of {units} units went, {waits} bytes wait, the list had {before}"
        );
        assert!(went > 100, "{what}: {went} units went");
        assert!(
            waits <= 2 * before,
            "{what}: {waits} bytes wait, of a list of {before}"
        );
    }
}

#[test]
fn a_page_goes_as_a_whole_if_there_is_no_memory_for_the_list_of_its_other_units() {
    let b = bench();
    b.cache.quiet(0);
    let there = || [0, 2, 4].map(|word| b.find(&key(1, A), word).is_some());
    for (is_refused, left) in [(false, [true, false, true]), (true, [false; 3])] {
        for word in [0, 2, 4] {
            if b.find(&key(1, A), word).is_none() {
                b.place(key(1, A), &piece(word, 0)).unwrap();
            }
        }
        let unit = b.find(&key(1, A), 2).unwrap().unit.slot;
        REFUSED.set(is_refused);
        let mut inner = b.cache.inner.lock();
        b.cache.cut(&mut inner, key(1, A), Some(&[unit]), Why::Code);
        drop(inner);
        REFUSED.set(false);
        assert_eq!(there(), left);
    }
    b.cache.quiet(0);
    b.cache.free();
    assert_eq!((b.cache.tally().units, b.cache.tally().pages), (0, 0));
}
