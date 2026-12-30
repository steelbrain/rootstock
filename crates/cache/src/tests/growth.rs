//! What each thing costs that is done to a cache with a few things in it, and to one with eight times as many. The steps are the
//! instructions that this thread did, as the CPU counted them: no loop is left out, and no other work on the machine counts.

use std::fs::{self, File};
use std::io::{Error, Read};
use std::os::fd::FromRawFd;
use std::{env, eprintln, format};

use super::*;

const FEW: u64 = 64;
const MANY: u64 = 8 * FEW;
/// Trees and lists that grow take a little more for each thing.
const MOST: f64 = 1.5;

/// The instructions of this thread outside the kernel: a count for each kind of core that the machine has.
struct Steps(Vec<File>);

impl Steps {
    fn new() -> Steps {
        // Where there are two kinds, each counts what ran on its own, and names itself by a number.
        let number = |name: &str| {
            let text = fs::read_to_string(format!("/sys/bus/event_source/devices/{name}/type"));
            text.ok()?.trim().parse::<u64>().ok()
        };
        let mut kinds: Vec<u64> = ["cpu_core", "cpu_atom"]
            .into_iter()
            .filter_map(number)
            .collect();
        if kinds.is_empty() {
            kinds.push(0);
        }
        Steps(kinds.into_iter().map(count).collect())
    }

    /// The counts and the times that they ran for, together, and the time that this thread did.
    fn now(&self) -> [u64; 3] {
        let one = |mut file: &File| {
            let mut bytes = [[0; 8]; 3];
            // Nothing is there to read where the CPU has no counter free: see `PINNED`.
            let whole = file.read_exact(bytes.as_flattened_mut());
            whole.expect("a counter of the CPU for this test alone");
            bytes.map(u64::from_ne_bytes)
        };
        let all: Vec<_> = self.0.iter().map(one).collect();
        let sum = |at: usize| all.iter().map(|one| one[at]).sum();
        [
            sum(0),
            sum(2),
            all.iter().map(|one| one[1]).max().unwrap_or(0),
        ]
    }

    fn of(&self, work: impl FnOnce()) -> u64 {
        let before = self.now();
        work();
        let after = self.now();
        let [count, ran, all] = [0, 1, 2].map(|at| after[at] - before[at]);
        // By a thousandth, as each kind of core is read by itself.
        assert!(
            all - all.min(ran) <= all / 1000 + 1000,
            "the CPU counted for {ran} ns of {all}"
        );
        count
    }
}

/// The count of instructions by the cores with this number, or by all if it is 0.
fn count(cores: u64) -> File {
    /// `struct perf_event_attr` in its first version, with the count of instructions.
    #[repr(C)]
    struct Attributes {
        kind: u32,
        size: u32,
        config: u64,
        rest: [u64; 3],
        flags: u64,
        last: [u64; 2],
    }
    /// Counted all the time that the thread runs, or never.
    const PINNED: u64 = 1 << 2;
    /// Neither the kernel's nor a hypervisor's.
    const OURS: u64 = 1 << 5 | 1 << 6;
    /// `PERF_FORMAT_TOTAL_TIME_ENABLED` and `PERF_FORMAT_TOTAL_TIME_RUNNING`.
    const TIMES: u64 = 3;
    let attributes = Attributes {
        kind: 0,
        size: size_of::<Attributes>() as u32,
        config: cores << 32 | 1,
        rest: [0, 0, TIMES],
        flags: OURS | PINNED,
        last: [0; 2],
    };
    let at = core::ptr::from_ref(&attributes);
    // SAFETY: the structure says its own size, and is only read. This thread, on any CPU, in no group.
    let fd = unsafe { libc::syscall(libc::SYS_perf_event_open, at, 0, -1, -1, 0) };
    assert!(
        fd >= 0,
        "this machine lets nobody count instructions: {}",
        Error::last_os_error()
    );
    // SAFETY: just opened, and nothing else has it.
    unsafe { File::from_raw_fd(fd as i32) }
}

const TABLE: u64 = 1 << 25;

/// A cache with room for many, for 3 vCPUs of which none is in the way.
fn roomy() -> Bench {
    let (b, _) = marking_in(bench_of(1 << 20));
    b
}

/// The `n`th page of code at one table.
fn nth(n: u64) -> Key {
    key((1 + n) * PAGE, TABLE + n * PAGE)
}

impl Bench {
    /// A page of code that nobody has found yet.
    fn put(&self, key: Key) {
        let unit = image(&piece(0, 0));
        let placed = self
            .cache
            .place(key, self.cache.now(), None, &unit, &self.at);
        placed.unwrap();
    }

    fn finds(&self, cpu: usize, key: Key, own: &mut Own) {
        let found = self.cache.find_by(cpu, &key, 0, self.cache.now(), own);
        assert!(found.is_some());
    }
}

/// Tables that lead to these pages alone.
fn leading(keys: impl Iterator<Item = Key>) -> Own {
    Own {
        table: 1,
        pages: keys
            .map(|key| (key.va_page, (key.frame, key.frame)))
            .collect(),
        ..Own::default()
    }
}

/// All pages of one table, found by vCPU 0 as one run.
fn one_run(n: u64) -> (Bench, Own) {
    let b = roomy();
    let mut own = leading((0..n).map(nth));
    for at in 0..n {
        b.put(nth(at));
        b.finds(0, nth(at), &mut own);
    }
    (b, own)
}

/// As many runs at one table, each of one page. vCPU 0 has the marks of all.
fn small_runs(n: u64) -> (Bench, Own) {
    let (b, own) = one_run(n);
    // What two programs lack that have the same table comes to one run.
    for at in 0..n {
        let mut its = Own {
            table: 2 + at,
            ..leading([nth(at)].into_iter())
        };
        b.finds(1, nth(at), &mut its);
    }
    assert_eq!(b.cache.tally().split[0], n - 1);
    (b, own)
}

/// A run at each of so many tables, found by vCPU 0.
fn many_tables(n: u64) -> (Bench, Own) {
    let b = roomy();
    let far = |at: u64| key((1 + at) * PAGE, (2 + at) * TABLE);
    let mut own = leading((0..n).map(far));
    for at in 0..n {
        b.put(far(at));
        b.finds(0, far(at), &mut own);
    }
    (b, own)
}

/// What is done, and the steps for each of so many things.
type Act = (&'static str, fn(&Steps, u64) -> u64);

const ACTS: [Act; 10] = [
    ("a page comes to a run", |steps, n| {
        let b = roomy();
        (0..n).for_each(|at| b.put(nth(at)));
        let mut own = leading((0..n).map(nth));
        steps.of(|| (0..n).for_each(|at| b.finds(0, nth(at), &mut own))) / n
    }),
    ("a vCPU finds a run, for each page", |steps, n| {
        let (b, mut own) = one_run(n);
        steps.of(|| b.finds(1, nth(0), &mut own)) / n
    }),
    (
        "a TLBI for a page of a run, and its way back",
        |steps, n| {
            let (b, mut own) = one_run(n);
            b.finds(1, nth(0), &mut own);
            steps.of(|| {
                for at in 0..n {
                    let va = nth(at).va_page;
                    b.cache.unmark(None, va..=va);
                    (0..3).for_each(|cpu| b.cache.quiet(cpu));
                    (0..2).for_each(|cpu| b.finds(cpu, nth(at), &mut own));
                }
            }) / n
        },
    ),
    (
        "a page of a run comes back after all were dropped",
        |steps, n| {
            let (b, mut own) = one_run(n);
            b.finds(1, nth(0), &mut own);
            for at in 0..n {
                b.cache.unmark(None, nth(at).va_page..=nth(at).va_page);
            }
            (0..3).for_each(|cpu| b.cache.quiet(cpu));
            let mut own = leading([].into_iter());
            steps.of(|| {
                for at in 0..n {
                    let key = nth(at);
                    own.pages.insert(key.va_page, (key.frame, key.frame));
                    b.finds(0, key, &mut own);
                }
            }) / n
        },
    ),
    ("a page leaves a run that somebody has", |steps, n| {
        let (b, _) = one_run(n);
        steps.of(|| {
            for at in 0..n {
                b.finds(1, nth(at), &mut leading([nth(at)].into_iter()));
            }
        }) / n
    }),
    (
        "a page comes to a table with runs that the vCPU has",
        |steps, n| {
            let (b, _) = small_runs(n);
            let new = |at| nth(n + at);
            (0..FEW).for_each(|at| b.put(new(at)));
            let mut own = leading((0..n + FEW).map(nth));
            steps.of(|| (0..FEW).for_each(|at| b.finds(0, new(at), &mut own))) / FEW
        },
    ),
    ("a TLBI of one table for one vCPU", |steps, n| {
        let (b, mut own) = many_tables(n);
        steps.of(|| {
            let va = 2 * TABLE..=3 * TABLE - 1;
            let forgotten = SpaceId::COMMON..=SpaceId::COMMON;
            b.cache.forget(Some(0), forgotten, va);
            b.finds(0, key(PAGE, 2 * TABLE), &mut own);
        })
    }),
    ("a way to other libraries and back", |steps, n| {
        let (b, mut own) = many_tables(n);
        steps.of(|| {
            let va = 2 * TABLE..=3 * TABLE - 1;
            let forgotten = SpaceId::COMMON..=SpaceId::COMMON;
            b.cache.forget(Some(0), forgotten, va);
            b.cache.give_back_taken(0, &mut own);
        })
    }),
    (
        "a region is placed, and goes with one of its pages",
        |steps, n| {
            let (b, _) = one_run(n);
            let pages = [nth(0), nth(1)];
            let region = regions::region(0, 4096, 64);
            steps.of(|| {
                let placed = b.cache.place_region(&pages, b.cache.now(), &region, &b.at);
                placed.unwrap();
                let mut inner = b.cache.inner.lock();
                b.cache.put_to_sleep(&mut inner, pages[1]);
            })
        },
    ),
    ("a TLBI of an ASID for one vCPU", |steps, n| {
        let (b, _) = many_tables(n);
        let its = SpaceId::own(9, 0)..=SpaceId::own(9, 1);
        steps.of(|| {
            b.cache.forget(Some(0), its, EVERYWHERE);
        })
    }),
];

#[test]
fn nothing_takes_more_steps_for_each_thing_the_more_there_are() {
    // GitHub's machines let nobody count. Each landing runs this on one that does.
    if env::var_os("GITHUB_ACTIONS").is_some() {
        eprintln!("not counted");
        return;
    }
    let steps = Steps::new();
    let mut grown = Vec::new();
    for (what, act) in ACTS {
        // What is only done once is done.
        act(&steps, FEW);
        let [few, many] = [FEW, MANY].map(|n| act(&steps, n));
        let line = format!("{few:>8} steps beside {FEW}, {many:>8} beside {MANY}: {what}");
        eprintln!("{line}");
        assert!(few != 0, "{what}: nothing was counted");
        if many as f64 > MOST * few as f64 {
            grown.push(line);
        }
    }
    assert!(grown.is_empty(), "{grown:#?}");
}
