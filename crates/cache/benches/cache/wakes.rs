//! What it costs that programs begin which others have run before them, each with its libraries at an address of its own (`-- wakes`), as a
//! browser's do: ten of them at once, all with the same 2,500 pages of one file, in the same order.
//!
//! A page and its units are as macOS's are on average: 17 units of some 1,100 bytes with nine ARM addresses in each, six ways out, and
//! notes of some 800 bytes. All of it is far more than a CPU's caches hold, as it is there. Ten programs have had the pages before and ended. It
//! makes no difference if they are alive or at work, as long as the kernel does a `TLBI` of all now and then.
//!
//! And what a program finds that begins beside forty at work, which have a page each at addresses of their own.

use super::{
    At, Bench, COPY, EXIT_STUB, areas, fail, marks, mix, only, round_of, template as small,
};
use cache::{Asked, Cache, ExitId, Found, Image, Key, Level, Mapping, PAGE, PlaceError};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;
use unit::{Ctx, Exit, JMP, Reloc, Row, SpaceId, Unit};

const UNITS: usize = 17;
const CODE: usize = 912;
const EXITS: usize = 6;
const PCS: u32 = 9;
/// From one unit of a page to the next.
const APART: u32 = 240;
/// The units that a program enters by an address as it comes to a page, and the ways out that ask to be linked there.
const ENTERED: usize = 2;
const LINKED: usize = 8;
/// A vCPU stays with a program for so many pages.
const IN_TURN: usize = 16;
/// And the kernel does a `TLBI` of all after so many.
const FLUSHED: usize = 256;

const FILE: u64 = 0x1_0000_0000;
const FURTHER: u64 = 0x1000_0000;

fn key(program: usize, page: usize) -> Key {
    Key {
        frame: 0x8_0000_0000 + page as u64 * PAGE,
        va_page: FILE + program as u64 * FURTHER + page as u64 * PAGE,
        ctx: Ctx(0),
    }
}

fn word(unit: usize) -> u32 {
    unit as u32 * APART
}

/// Where a way out goes: half stay in the page, and most of the others go to few pages.
fn target(page: usize, unit: usize, exit: usize) -> (usize, usize) {
    if exit.is_multiple_of(2) {
        return (page, (unit + 1 + exit) % UNITS);
    }
    let random = mix((page * UNITS + unit) * EXITS + exit);
    let part = (random % 1000) as f64 / 1000.0;
    ((part.powi(3) * page as f64) as usize, random / 1000 % UNITS)
}

fn template() -> Unit {
    let mut unit = small();
    let hosts = core::array::from_fn::<_, EXITS, _>(|n| CODE - 5 - 8 * (EXITS - 1 - n));
    unit.code = vec![0x90; CODE];
    for host in hosts {
        unit.code[host] = JMP;
    }
    unit.exits = hosts
        .map(|host| Exit {
            host: host as u32,
            target: 0,
            stays: false,
        })
        .into();
    unit.relocs.extend((1..PCS).map(|n| Reloc::GuestPc {
        at: 16 + n * 90,
        add: 8,
    }));
    unit
}

fn become_unit(template: &mut Unit, page: usize, unit: usize) {
    let moved = word(unit).wrapping_sub(template.used[0].start);
    let used = &mut template.used[0];
    *used = used.start.wrapping_add(moved)..used.end.wrapping_add(moved);
    template.entries[0].word = word(unit);
    let row = |row: &mut Row| row.word = row.word.wrapping_add(moved);
    template.side.iter_mut().for_each(row);
    for (n, exit) in template.exits.iter_mut().enumerate() {
        let (to, its) = target(page, unit, n);
        let to = key(0, to).va_page + u64::from(word(its)) * 4;
        exit.target = to.wrapping_sub(key(0, page).va_page).cast_signed();
    }
}

/// What the tables of a program lead to.
fn look(program: usize) -> impl Fn(&mut [Asked]) {
    move |pages| {
        for page in pages {
            let its = page.key.va_page.wrapping_sub(key(program, 0).va_page) < FURTHER;
            page.found = its.then_some(Mapping::PAGE);
        }
    }
}

/// The time of all vCPUs, in ns.
#[derive(Default)]
struct Took {
    first: AtomicU64,
    placed: AtomicU64,
    again: AtomicU64,
    links: AtomicU64,
    new: AtomicUsize,
}

struct Programs {
    b: Bench,
    pages: usize,
}

impl Programs {
    fn new(cpus: usize, pages: usize, megabytes: usize) -> Programs {
        let (stubs, [user, kernel, user_tables, kernel_tables]) = areas([megabytes, 1, 16, 1]);
        let level = |code, tables| Level { code, tables };
        let (user, kernel) = (level(user, user_tables), level(kernel, kernel_tables));
        let b = Bench {
            cache: Cache::new(user, kernel, cpus, 4096).marking(marks(cpus)),
            at: At(stubs),
        };
        Programs { b, pages }
    }

    fn find(&self, cpu: usize, program: usize, page: usize, unit: usize) -> Option<Found> {
        let (cache, key) = (&self.b.cache, key(program, page));
        cache.find(cpu, &key, word(unit), cache.now(), look(program))
    }

    fn place(&self, template: &mut Unit, program: usize, page: usize) {
        for unit in 0..UNITS {
            become_unit(template, page, unit);
            let Ok(image) = Image::new(template, &COPY) else {
                fail("the template is no unit");
            };
            let cache = &self.b.cache;
            let placed = cache.place(key(program, page), cache.now(), None, &image, &self.b.at);
            match placed {
                Ok(_) | Err(PlaceError::Overtaken | PlaceError::Later) => {}
                Err(error) => fail(&format!("page {page}: {error:?}")),
            }
        }
    }

    /// A program comes to a page, whose units are made if nobody has any for it.
    fn comes(&self, (cpu, program): (usize, usize), page: usize, unit: &mut Unit, took: &Took) {
        let add = |to: &AtomicU64, since: Instant| {
            to.fetch_add(since.elapsed().as_nanos() as u64, Relaxed);
        };
        let start = Instant::now();
        let found = self.find(cpu, program, page, 0);
        add(&took.first, start);
        if found.is_none() {
            let start = Instant::now();
            self.place(unit, program, page);
            took.new.fetch_add(1, Relaxed);
            add(&took.placed, start);
        }
        let start = Instant::now();
        for unit in 0..ENTERED {
            self.find(cpu, program, page, unit * 7);
        }
        add(&took.again, start);
        let start = Instant::now();
        for n in 0..LINKED {
            let (unit, way) = (n * 5 % UNITS, n % EXITS);
            let (to, its) = target(page, unit, way);
            if let Some(from) = self.find(cpu, program, page, unit)
                && let Some(to) = self.find(cpu, program, to, its)
            {
                let exit = ExitId(from.host + (CODE + way * EXIT_STUB) as u64 + 5);
                self.b.cache.link(exit, to);
            }
        }
        add(&took.links, start);
        self.b.cache.quiet(cpu);
    }

    fn flush(&self) {
        self.b
            .cache
            .forget(None, SpaceId(0)..=SpaceId(u32::MAX), 0..=u64::MAX);
    }

    /// Programs come to all pages, some at once on each vCPU.
    fn run(&self, cpus: usize, programs: core::ops::Range<usize>, flushes: bool) -> Took {
        let took = Took::default();
        let ways: Vec<AtomicUsize> = programs.clone().map(|_| AtomicUsize::new(0)).collect();
        let done = AtomicUsize::new(0);
        round_of(cpus, |cpu| {
            let mut unit = template();
            self.b.cache.quiet(cpu);
            for turn in 0.. {
                let its = (turn * cpus + cpu) % ways.len();
                if ways.iter().all(|way| way.load(Relaxed) >= self.pages) {
                    break;
                }
                let program = programs.start + its;
                self.b.cache.go_to(cpu, SpaceId(program as u32 + 1));
                let first = ways[its].fetch_add(IN_TURN, Relaxed);
                for page in first..self.pages.min(first + IN_TURN) {
                    self.comes((cpu, program), page, &mut unit, &took);
                    if flushes && done.fetch_add(1, Relaxed) % FLUSHED == FLUSHED - 1 {
                        self.flush();
                        self.b.cache.quiet(cpu);
                    }
                }
            }
            self.b.cache.away(cpu);
        });
        took
    }

    fn print(&self, name: &str, all: usize, before: &cache::Tally, took: &Took) {
        let now = self.b.cache.tally();
        let us = |time: &AtomicU64| time.load(Relaxed) as f64 / 1e3 / all as f64;
        let copies: Vec<u64> = (0..3).map(|n| now.copies[n] - before.copies[n]).collect();
        println!(
            "{name:<44} {:>7.1} {:>7.1} {:>7.1} {:>7.1} | moved {:>6} slept {:>6} made {:>6} of {all}; asked, awake, unused {copies:?}; linked {} waited {}",
            us(&took.first),
            us(&took.again),
            us(&took.links),
            us(&took.placed),
            now.taken_over - before.taken_over,
            now.slept - before.slept,
            took.new.load(Relaxed),
            now.links[0] - before.links[0],
            now.waited[0] - before.waited[0],
        );
    }
}

pub(crate) fn wakes() {
    println!(
        "us of a vCPU's time for a page that a program comes to: the first lookup, those of other entries, links, units made"
    );
    for cpus in [1, 4] {
        let all = Programs::new(cpus, 2_500, 1024);
        all.run(cpus, 0..10, true);
        for program in 0..10 {
            all.b.cache.forget(None, only(program + 1), 0..=u64::MAX);
        }
        (0..cpus).for_each(|cpu| all.b.cache.quiet(cpu));
        let before = all.b.cache.tally();
        println!(
            "{} units of {} bytes of code and {} of notes in {} pages",
            before.units,
            before.code[0] / before.units,
            before.notes / before.units,
            before.pages
        );
        let took = all.run(cpus, 10..20, true);
        let name = format!("ten programs begin on {cpus} vCPUs");
        all.print(&name, 10 * all.pages, &before, &took);
    }
    many();
}

/// Forty programs are at work with the same pages, and with so many more that have ended, of higher addresses, one begins.
fn many() {
    for (alive, ended) in [(20, 1), (40, 1), (40, 20)] {
        let all = Programs::new(1, 300, 1024);
        all.run(1, 0..alive + ended, false);
        for program in alive..alive + ended {
            all.b
                .cache
                .forget(None, only(program as u32 + 1), 0..=u64::MAX);
        }
        all.b.cache.quiet(0);
        let mut before = all.b.cache.tally();
        // The first puts them to sleep, and the next may have them.
        for program in 100..104 {
            let took = all.run(1, program..program + 1, false);
            all.b.cache.quiet(0);
            let name = format!("{alive} at work, {ended} ended, number {}", program - 99);
            all.print(&name, all.pages, &before, &took);
            before = all.b.cache.tally();
        }
    }
}
