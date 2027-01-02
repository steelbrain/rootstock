//! Programs that measure, one to a file. Each repeats the shape of something that is slow in a real system: how many pages,
//! tables and vCPUs, in which order. `cargo xtask case` runs them, and compares monitors by what they say.
//!
//! A case has parts, each with a name. It writes `begin NAME` where a part begins that is measured, and `NAME: MIDDLE ns, LEAST to
//! MOST, of COUNT` behind it, both by [`Samples`]. Between them stands `turn TIMES` now and then and `end TIMES` in the end: how
//! often it was done since the line before, for what the CPU has counted from the one to the other; `skip 0` leaves that out, as something was
//! only got ready. All parts together take a few seconds. What a case does for the first time is
//! in no sample, as it is translated then.
mod aged;
mod ahead;
mod alive;
mod all;
mod apps;
mod asks;
mod atomics;
mod back;
mod begin;
mod begins;
mod blocks;
mod branches;
mod calls;
mod clash;
mod click;
mod clock;
pub(crate) mod common;
mod copies;
mod crowd;
mod device;
mod disk;
mod ends;
mod engine;
mod events;
mod exits;
mod far;
mod fill;
mod forks;
mod full;
mod hash;
mod imports;
mod in_use;
mod inside;
mod invalid;
mod jit;
mod kernel_calls;
mod kernel_code;
mod kicks;
mod large;
mod late;
mod lock;
mod lookup;
mod missed;
mod numbers;
mod opens_again;
mod own_page;
mod page;
mod pairs;
mod parts;
mod products;
mod queue;
mod range;
mod relay;
mod remainder;
mod reopened;
mod retain;
mod send;
mod slept;
mod slide;
mod sparse;
mod stops;
mod switch;
mod timer;
mod tiny;
mod turned;
mod visits;
mod wake;
mod ways;
mod window;
mod words;

use core::sync::atomic::Ordering::SeqCst;

use crate::programs::{EFFORT, RUNNING};

/// Runs a case on the first vCPU.
pub(crate) fn run(number: usize, name: &str) {
    RUNNING.store(number, SeqCst);
    match name {
        "aged" => aged::run(),
        "all" => all::run(),
        "apps" => apps::run(),
        "atomics" => atomics::run(),
        "back" => back::run(),
        "blocks" => blocks::many(),
        "one-block" => blocks::one(),
        "left-blocks" => blocks::left(),
        "branches" => branches::run(),
        "calls" => calls::run(),
        "copies" => copies::run(),
        "crowd" => crowd::run(),
        "day" => apps::day(),
        "device" => device::run(),
        "engine" => engine::run(),
        "disk" => disk::run(),
        "exits" => exits::run(),
        "events" => events::run(),
        "timer" => timer::run(),
        "wake" => wake::run(),
        "far" => far::run(),
        "full" => full::run(),
        "rush" => full::rush(),
        "hash" => hash::run(),
        "imports" => imports::run(),
        "jit" => jit::run(),
        "kernel-calls" => kernel_calls::run(),
        "kernel-code" => kernel_code::run(),
        "kicks" => kicks::run(),
        "late" => late::run(),
        "lookup" => lookup::run(),
        "send" => send::run(),
        "numbers" => numbers::run(),
        "own-page" => own_page::run(),
        "clash" => clash::run(),
        "clock" => clock::run(),
        "click" => click::click(),
        "opening" => click::opening(),
        "drag" => click::drag(),
        "slept" => slept::run(),
        "slide" => slide::run(),
        "sparse" => sparse::run(),
        "begins" => begins::run(),
        "alive" => alive::run(),
        "forks" => forks::run(),
        "opens-again" => opens_again::run(),
        "stops" => stops::run(),
        "inside" => inside::run(),
        "invalid" => invalid::run(),
        "switch" => switch::run(),
        "page" => page::run(),
        "pairs" => pairs::run(),
        "parts" => parts::run(),
        "asks" => asks::run(),
        "window" => window::run(),
        "products" => products::run(),
        "tiny" => tiny::run(),
        "prefetch" => ahead::run(),
        "turned" => turned::run(),
        "large" => large::run(),
        "in-use" => in_use::run(),
        "queue" => queue::run(14),
        "queue-of-8" => queue::run(8),
        "range" => range::run(),
        "relay" => relay::run(),
        "remainder" => remainder::run(),
        "reopened" | "reopened-full" => reopened::run(),
        "words" => words::run(),
        "retain" => retain::run(8),
        "retain-on-14" => retain::run(14),
        "take" => retain::takes(8),
        "write" => retain::writes(8),
        "fill" => fill::run(),
        "missed" => missed::run(),
        "begin" => begin::run(),
        "starts" => begin::starts::run(),
        "ends" => ends::run(),
        "sides" => begin::sides(true),
        "straight" => begin::sides(false),
        "ways" => ways::run(),
        _ => say!("{name} is listed and not there"),
    }
}

/// What the other vCPUs do once started.
pub(crate) fn other(number: usize, name: &str) -> ! {
    match name {
        "asks" => asks::other(number),
        "atomics" => atomics::other(),
        "back" => back::other(number),
        "clash" => clash::other(),
        "clock" => clock::other(),
        "click" | "opening" => click::other(number),
        "drag" => click::hands(number),
        "crowd" => crowd::other(),
        "day" => apps::other(),
        "full" => full::others(number),
        "rush" => full::others_in_the_rush(number),
        "disk" => disk::other(),
        "engine" => engine::other(),
        "events" => events::other(),
        "wake" => wake::other(),
        "jit" => jit::other(),
        "kicks" => kicks::other(),
        "late" => late::other(number),
        "pairs" => pairs::other(number),
        "own-page" => own_page::other(),
        "page" => page::other(),
        "slept" => slept::other(),
        "slide" => slide::other(number),
        "queue" | "queue-of-8" => queue::other(),
        "begins" => begins::other(number),
        "forks" => forks::other(number),
        "opens-again" => opens_again::other(number),
        "range" => range::other(),
        "relay" => relay::other(),
        "retain" | "retain-on-14" | "take" | "write" => retain::other(),
        "fill" => fill::other(number),
        "aged" => aged::other(number),
        "begin" => begin::other(number),
        "starts" => begin::starts::other(number),
        "ends" => ends::other(number),
        _ => {
            say!("{name} has nothing to do for vCPU {number}");
            crate::psci::off()
        }
    }
}

/// The virtual counter.
pub(crate) fn now() -> u64 {
    // SAFETY: only waits, so that the counter is read neither before nor after its turn.
    unsafe { core::arch::asm!("isb", options(nomem, nostack)) };
    read!("cntvct_el0")
}

fn is_counted() -> bool {
    EFFORT.load(SeqCst) == bare::COUNTED
}

const MOST: usize = 256;

/// How long something took, each time.
pub(crate) struct Samples {
    name: &'static str,
    /// Picoseconds.
    all: [u64; MOST],
    count: usize,
    /// Since the last line: how often it was done, and how long that took. Nothing of one whose lines another one writes.
    since: Option<(u64, u64)>,
}

impl Samples {
    /// The part begins here. What it needs is ready, and was done before.
    pub(crate) fn begin(name: &'static str) -> Samples {
        say!("begin {name}");
        if is_counted() {
            // SAFETY: the monitor that counts knows it: it begins again from nothing.
            unsafe { core::arch::asm!("hlt #0x7a11") };
        }
        Samples {
            since: Some((0, 0)),
            ..Samples::beside(name)
        }
    }

    /// For another time of the same part, which has begun.
    pub(crate) fn beside(name: &'static str) -> Samples {
        Samples {
            name,
            all: [0; MOST],
            count: 0,
            since: None,
        }
    }

    /// What the CPU has counted since the last line isn't the part's: something was got ready. Nothing if some of the part is in it.
    pub(crate) fn leave_out(&self) {
        if self.since == Some((0, 0)) {
            say!("skip 0");
        }
    }

    /// Something that was done `times` times took so many ticks of the counter. The counter may be a slow one, so it should
    /// be many.
    pub(crate) fn add(&mut self, ticks: u64, times: u64) {
        let hz = read!("cntfrq_el0");
        let each = u128::from(ticks) * 1_000_000_000_000 / u128::from(hz * times);
        if let Some(place) = self.all.get_mut(self.count) {
            *place = each as u64;
            self.count += 1;
        }
        if let Some((done, took)) = &mut self.since {
            *done += times;
            *took += ticks;
            // So that the line itself is nothing against it.
            if *took >= hz / 200 {
                say!("turn {done}");
                self.since = Some((0, 0));
            }
        }
    }

    /// Whether there is no room for another.
    pub(crate) fn is_full(&self) -> bool {
        self.count == MOST
    }

    /// The part ends here.
    pub(crate) fn tell(self) {
        self.tell_middle();
    }

    /// The same. Gives the middle one, in picoseconds.
    pub(crate) fn tell_middle(mut self) -> u64 {
        // Before what follows is translated.
        if let Some((done, _)) = self.since {
            if is_counted() {
                // SAFETY: the monitor that counts knows it: it tells what it has.
                unsafe { core::arch::asm!("hlt #0x7a12") };
            }
            say!("end {done}");
        }
        let name = self.name;
        let all = &mut self.all[..self.count];
        all.sort_unstable();
        if let (Some(&least), Some(&most)) = (all.first(), all.last()) {
            let ns = |ps: u64| (ps / 1000, ps % 1000 / 100);
            let [middle, least, most] = [all[all.len() / 2], least, most].map(ns);
            say!(
                "{name}: {}.{} ns, {}.{} to {}.{}, of {}",
                middle.0,
                middle.1,
                least.0,
                least.1,
                most.0,
                most.1,
                all.len()
            );
        }
        all.get(all.len() / 2).copied().unwrap_or(0)
    }
}

/// A part of a case that is nothing but `each`, which does a thing `times` times.
pub(crate) fn measure(name: &'static str, times: u64, mut each: impl FnMut()) {
    let mut each = || {
        let since = now();
        each();
        now() - since
    };
    each();
    let mut samples = Samples::begin(name);
    while !samples.is_full() {
        samples.add(each(), times);
    }
    samples.tell();
}
