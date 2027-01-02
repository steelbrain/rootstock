//! Runs the measuring programs of [`bare`] on one or more monitors, by turns: `case [--wide] PROGRAMS [--counts | --small-pages | --small-code | --code | --file | --forgotten | --rest | --own | --x86 KERNEL | --rounds N [--file]]
//! MONITOR... -- [NAME...]`. `cargo xtask case` builds the files and starts this. With `--counts`, ROOTSTOCK_TIMELINE=FILE leaves what each vCPU did when in
//! FILE-NAME, one for each case: the form is in the monitor's `timeline.rs`. With `--rest` each monitor starts with an empty translation
//! file, once with some seconds of rest in the case and behind it and once with none, and then once more with what is in that file. With `--own`
//! each has a vCPU of its own for work that can wait, and then none. With `--rounds` each is started once a round, and what a part takes is compared
//! with the first one's in the same round, and for the last monitor with the best that it ever took: many times that is an error.

#[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
mod apart;
#[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
mod best;
#[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
mod whose;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod on_kvm {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use abi::Span;
    use bare::{CASES, COUNTED, Case, DISK, ENGINE, FAR, FAR_LEN, LOAD, PROGRAMS, RAM, RESTS_AT};
    use run_vm::{Control, End, Machine, Wide, flat};

    use crate::apart::{against, word};
    use crate::best;
    use crate::whose::Whose;

    type Error = Box<dyn std::error::Error>;

    const STARTS: usize = 5;
    /// Of `--rest`, in seconds.
    const REST: u64 = 4;
    /// The entry that makes a monitor with self-tests run one, by the number in `arm_x0`.
    const SELFTEST: u64 = u64::MAX;
    /// What a case writes for this program alone.
    const MARKS: [&str; 4] = ["begin ", "skip ", "turn ", "end "];

    /// Cases that leave the machine only between their parts.
    const STAYS: [&str; 1] = ["relay"];

    /// For an event that is to count in ARM's code alone.
    const RING_3: u64 = 1 << 16;
    /// Always counted.
    const ALWAYS: [(&str, u64); 2] = [("cycles", 0x76), ("instrs", 0xc0)];
    /// A guest has five counters, so these take turns within each part of a case, and each start begins with others. By AMD's
    /// numbers, with what [`Machine::count`] says of them.
    const BY_TURNS: [[(&str, u64); 3]; 11] = [
        // Slots for operations that nothing came for from the front end; branches that the decoder had to find, as nothing
        // foretold them; and those foretold wrongly.
        [
            ("no code", 0x1_0000_01a0),
            ("unseen", 0x91),
            ("wrong", 0xc3),
        ],
        // Of the wrong ones, returns and jumps to an address in a register or in memory. All that were taken.
        [("wrong ret", 0xc9), ("wrong ind", 0xca), ("taken", 0xc4)],
        // Of the wrong ones, those that were taken, and those that were conditional and went the other way. All conditional ones.
        [
            ("wrong tkn", 0xc5),
            ("wrong dir", 0x1_0000_00c7),
            ("cond", 0xd1),
        ],
        // Code that wasn't in the cache of decoded operations, in L1 and in L2.
        [
            ("no opc", 0x2_0000_048f),
            ("no L1i", 0x1_0000_188e),
            ("no L2i", 0x0164),
        ],
        // Code whose address only the second TLB had, or none; and data whose address none had.
        [("TLB2 i", 0x84), ("walk i", 0x0f85), ("walk d", 0xf045)],
        // Data that wasn't in L1; loads that had to wait for a store that overlaps; and cycles in which nothing was retired.
        [("no L1d", 0x5f43), ("overlap", 0x0224), ("idle", 0x1bd6)],
        // Of the last, those in which there was nothing to retire, and those in which the oldest waited for a load. Operations
        // that were retired.
        [("none", 0x01d6), ("load", 0xa2d6), ("retired", 0xc1)],
        // All that were sent off; and slots for one that got none as nothing behind it had room, or as it was the turn of the
        // core's other thread.
        [
            ("sent", 0x07aa),
            ("no room", 0x1_0000_1ea0),
            ("other's", 0x1_0000_60a0),
        ],
        // Data whose address only the second TLB had; and data that came from L3, and from memory.
        [
            ("TLB2 d", 0x0f45),
            ("from L3", 0x0243),
            ("from mem", 0x4843),
        ],
        // Cycles in which not one operation came, of those with room for six; branches that the second table of targets had, and not the
        // first; and operations that the decoder sent, not the cache of them.
        [
            ("none came", 0x1_0600_01a0),
            ("BTB 2", 0x8b),
            ("decoded", 0x01aa),
        ],
        // Lines of code that came into L1 from L2 and from beyond; and operations from the cache of decoded ones.
        [
            ("L1i of L2", 0x82),
            ("L1i of far", 0x83),
            ("cached", 0x02aa),
        ],
    ];
    /// So that three starts have each of them first, second or third.
    const NEXT_START: usize = 3;
    /// With `--small-code`, so much of the monitor's code at least is to be led to by entries of 2 MiB: its own text isn't, the translated
    /// code is. The times are shown and not judged. How much they gain is the CPU's: one with a large second TLB gains nothing by them here.
    const LARGE_CODE: f64 = 0.9;
    /// A CPU sends off so many operations at most in a cycle.
    const SLOTS: f64 = 6.0;

    pub(super) fn main() -> Result<(), Error> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let at = args.iter().position(|&arg| arg == "--");
        let (files, names) = args.split_at(at.unwrap_or(args.len()));
        let (is_wide, files) = match files {
            ["--wide", rest @ ..] => (true, rest),
            _ => (false, files),
        };
        let names = names.get(1..).unwrap_or_default();
        let (programs, how, monitors) = match files {
            [programs, "--x86", _, monitors @ ..] => (programs, "--x86", monitors),
            [programs, "--rounds", _, "--file", monitors @ ..] => (programs, "--rounds", monitors),
            [programs, "--rounds", _, monitors @ ..] => (programs, "--rounds", monitors),
            [programs, how, monitors @ ..] if how.starts_with("--") => (programs, *how, monitors),
            [programs, monitors @ ..] => (programs, "", monitors),
            [] => {
                return Err(
                    "usage: case [--wide] PROGRAMS [--counts | --small-pages | --small-code | --code | --file | --forgotten | --rest | --own | --x86 KERNEL | --rounds N [--file]] MONITOR... -- [NAME...]"
                        .into(),
                );
            }
        };
        let (counts, small) = (how == "--counts", how == "--small-pages");
        let small_code = how == "--small-code";
        let rings = if how == "--code" { RING_3 } else { 0 };
        // With it nothing is counted, but for a case that leaves the machine only between its parts: a guest with counters pays some
        // microseconds more for each way out of the machine and back.
        let kernel = match files {
            [_, "--x86", kernel, ..] => Some(monitor(kernel)?),
            _ => None,
        };
        let rounds: Option<usize> = match files {
            [_, "--rounds", rounds, ..] => Some(rounds.parse()?),
            _ => None,
        };
        let rounds_with_file = matches!(files, [_, "--rounds", _, "--file", ..]);
        let programs = Programs {
            file: std::fs::read(programs)?,
            is_wide,
        };
        let loaded: Vec<_> = monitors
            .iter()
            .map(|file| monitor(file))
            .collect::<Result<_, _>>()?;
        for name in names {
            if *name == DISK {
                return Err("the disk is QEMU's: cargo xtask disk".into());
            }
            if *name == ENGINE {
                return Err(
                    "only QEMU's vmapple board has the AES engine: see the crate aes".into(),
                );
            }
            if !CASES.iter().any(|case| case.name == *name) {
                return Err(format!("there is no case {name}").into());
            }
        }
        let mut over = 0;
        for (number, case) in CASES.iter().enumerate() {
            if names.is_empty() && ![DISK, ENGINE].contains(&case.name)
                || names.contains(&case.name)
            {
                println!("{}", case.name);
                if let Some(rounds) = rounds {
                    let stores: Vec<_> = (0..monitors.len()).map(store).collect();
                    let place = |which: usize| Place {
                        monitor: &loaded[which],
                        small_pages: false,
                        small_code: None,
                        is_x86: false,
                        store: rounds_with_file.then(|| (stores[which].as_path(), None)),
                        has_own: false,
                        forgotten: false,
                    };
                    let start =
                        |which| run(place(which), &programs, number, case, Look::Times, rings);
                    let its = by_rounds(
                        monitors,
                        &loaded,
                        rounds,
                        case.name,
                        rounds_with_file,
                        start,
                    );
                    for store in stores.iter().filter(|store| store.exists()) {
                        std::fs::remove_file(store)?;
                    }
                    over += its?;
                } else if counts {
                    for (file, monitor) in monitors.iter().zip(&loaded) {
                        let store = store(0);
                        let mut place = Place {
                            monitor,
                            small_pages: false,
                            small_code: None,
                            is_x86: false,
                            store: None,
                            has_own: false,
                            forgotten: false,
                        };
                        // A page is one large unit only if it comes from the file.
                        let has_file = case.name == "in-use";
                        if has_file && monitors.last() == Some(file) {
                            // Long enough for what the monitor has vCPUs without work for: it begins after two seconds, and looks at what came of
                            // that after two more.
                            place.store = Some((&store, Some(REST + 2)));
                            let told = run(place, &programs, number, case, Look::Whose, rings)?;
                            holds_are_short(&told.log)?;
                        }
                        if has_file {
                            place.store = Some((&store, Some(REST)));
                            run(place, &programs, number, case, Look::Times, rings)?;
                            place.store = Some((&store, None));
                        }
                        let told = run(place, &programs, number, case, Look::Whose, rings)?;
                        if let Some(file) = std::env::var_os("ROOTSTOCK_TIMELINE") {
                            let file = format!("{}-{}", file.display(), case.name);
                            std::fs::write(file, &told.timeline)?;
                        }
                        println!("{file}");
                        tell_parts(&told);
                        // Older ones, which stand before the last, don't say all that it needs.
                        if case.name == "rush" && monitors.last() == Some(file) {
                            makes_room_gently(&told.log)?;
                        }
                        if case.name == "events" && monitors.last() == Some(file) {
                            drops_pages_at_once(&told.log)?;
                        }
                        if has_file {
                            std::fs::remove_file(&store)?;
                            makes_room_sparingly(&told.log)?;
                        }
                        let gone = thrown_out(&told.log);
                        // These are about it.
                        if gone != 0
                            && !["apps", "full", "rush", "day", "turned", "large", "in-use"]
                                .contains(&case.name)
                        {
                            return Err(format!(
                                "the cache was full and threw out {gone} units: the numbers are of that, not of {}",
                                case.name
                            )
                            .into());
                        }
                    }
                } else {
                    let sizes: &[(bool, Option<bool>, &str)] = if small {
                        &[(true, None, ", small pages"), (false, None, "")]
                    } else if small_code {
                        let small = (false, Some(true), ", its code in small pages");
                        &[small, (false, Some(false), ", its code in large pages")]
                    } else {
                        &[(false, None, "")]
                    };
                    let stores: Vec<_> = (0..2 * monitors.len()).map(store).collect();
                    let forgotten = how == "--forgotten";
                    let (has_file, rests) = (how == "--file" || forgotten, how == "--rest");
                    let (mut names, mut places): (Vec<_>, Vec<_>) = monitors
                        .iter()
                        .zip(&loaded)
                        .flat_map(|(file, monitor)| {
                            sizes.iter().map(move |&(small_pages, small_code, pages)| {
                                let place = Place {
                                    monitor,
                                    small_pages,
                                    small_code,
                                    is_x86: false,
                                    store: None,
                                    has_own: false,
                                    forgotten: false,
                                };
                                (format!("{file}{pages}"), place)
                            })
                        })
                        .unzip();
                    if rests || forgotten {
                        (names, places) = (Vec::new(), Vec::new());
                    }
                    if how == "--own" {
                        let with: Vec<_> = (places.iter())
                            .map(|place| Place {
                                has_own: true,
                                ..*place
                            })
                            .collect();
                        let its = names
                            .iter()
                            .map(|name| format!("{name}, with a vCPU of its own"));
                        names = its.chain(names.iter().cloned()).collect();
                        places = with.into_iter().chain(places).collect();
                    }
                    let (own, _) = stores.as_chunks::<2>();
                    for ((file, monitor), [store, other]) in monitors.iter().zip(&loaded).zip(own) {
                        let place = Place {
                            monitor,
                            small_pages: false,
                            small_code: None,
                            is_x86: false,
                            store: Some((store, None)),
                            has_own: false,
                            forgotten: false,
                        };
                        for (store, rest) in
                            [(store, 0), (other, REST)].into_iter().filter(|_| rests)
                        {
                            for (new, has) in [(Some(rest), "empty"), (None, "as that left it")] {
                                names.push(format!("{file}, file {has}, rest {rest} s"));
                                let store = Some((store.as_path(), new));
                                places.push(Place { store, ..place });
                            }
                        }
                        if has_file {
                            // What the others find there.
                            run(place, &programs, number, case, Look::Times, rings)?;
                            names.push(format!(
                                "{file}, with what an earlier start has put into the file"
                            ));
                            places.push(place);
                        }
                        if forgotten {
                            // One of its own, as the other place's lies in the host's memory.
                            let store = Some((other.as_path(), None));
                            let place = Place { store, ..place };
                            run(place, &programs, number, case, Look::Times, rings)?;
                            names
                                .push(format!("{file}, and the host forgets it 20 times a second"));
                            places.push(Place { forgotten, ..place });
                        }
                    }
                    if let Some(kernel) = kernel.as_ref().filter(|_| !case.x86.is_empty()) {
                        names.push("an x86-64 kernel in place of all that".to_owned());
                        places.push(Place {
                            monitor: kernel,
                            small_pages: false,
                            small_code: None,
                            is_x86: true,
                            store: None,
                            has_own: false,
                            forgotten: false,
                        });
                    }
                    let counted = kernel.is_none() || STAYS.contains(&case.name);
                    let look = |turn| {
                        if counted {
                            Look::Cpu(turn)
                        } else {
                            Look::Times
                        }
                    };
                    let told = compare(&names, &places, counted, |place, turn| {
                        run(place, &programs, number, case, look(turn), rings)
                    });
                    for store in stores.iter().filter(|store| store.exists()) {
                        std::fs::remove_file(store)?;
                    }
                    told?;
                }
            }
        }
        if rounds.is_some() {
            println!("SPEED done");
        }
        if over != 0 {
            return Err(format!(
                "{over} parts are far from the best that they ever took: the lines with SPEED over"
            )
            .into());
        }
        Ok(())
    }

    /// What the monitor counted in each part, and what each vCPU did meanwhile.
    fn tell_parts(told: &Told) {
        for line in told.console.lines() {
            if !MARKS.iter().any(|mark| line.starts_with(mark)) {
                println!("  {line}");
            }
        }
        let mut parts = told.whose.iter();
        // Behind the last part it tells once more, of the end.
        for (_, line) in told
            .log
            .lines()
            .filter_map(|line| line.split_once("counts: "))
        {
            if line.contains(" on all vCPUs together") {
                match parts.next() {
                    Some((name, Some(whose))) => println!("  {name}\n{whose}"),
                    Some((name, None)) => println!("  {name}"),
                    None => println!("  behind them"),
                }
            }
            println!("    {line}");
        }
    }

    /// The last number that the monitor's log has behind this name.
    fn last_of(log: &str, name: &str) -> Option<u64> {
        let (_, said) = log.rsplit_once(name)?;
        said.split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    }

    /// How many units went to make room for others, by the last that the monitor's log says of it.
    fn thrown_out(log: &str) -> u64 {
        let gone = ["gone_for_notes: ", "gone_for_code: "].map(|name| last_of(log, name));
        gone.into_iter().flatten().sum()
    }

    /// Whether whoever makes room does it in small bites, and hears what it is called for between them. The first bound needs no clock. The second
    /// is without the host's pauses and the waits for vCPUs that had no CPU, so it holds on a host with fewer CPUs than the machine too.
    fn makes_room_gently(log: &str) -> Result<(), Error> {
        /// One request takes less than this part of all that the notes ever took.
        const PART: u64 = 32;
        /// For so many microseconds no vCPU works without an ear for an interrupt.
        const BUSY: u64 = 15_000;
        let [bite, all] = ["most_notes_at_once: ", "most_notes: "].map(|name| last_of(log, name));
        let (bite, all) = (bite.ok_or("no count of bites")?, all.ok_or("no notes")?);
        let busy = log
            .lines()
            .filter_map(|line| line.split_once("counts: busy without an ear for over "))
            .filter_map(|(_, line)| line.split_once(" times, ")?.1.split_once(" us at most: "))
            // Neither the VMM's writes to the console nor the telling of all this is what the case is about.
            .filter(|(_, what)| {
                let told = ["fault: by hand", "an instruction's work"];
                !told.iter().any(|name| what.starts_with(name))
            })
            .filter_map(|(us, _)| us.trim().parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        println!(
            "  one request took {bite} of {all} bytes of notes at most; a vCPU worked for {busy} us at most without an ear"
        );
        if bite == 0 || bite * PART > all {
            return Err(format!("one request for room took {bite} of {all} bytes of notes").into());
        }
        if busy > BUSY {
            return Err(
                format!("a vCPU worked for {busy} us without an ear for interrupts").into(),
            );
        }
        Ok(())
    }

    /// Whether a kernel's `TLBI` for a page where no code is stays in the unit. Out of it and back in takes some 2,600 instructions more.
    fn drops_pages_at_once(log: &str) -> Result<(), Error> {
        /// At most one of so many goes the long way.
        const PART: u64 = 10;
        let [done, others] = ["in_the_unit: ", "by_the_long_way: "].map(|name| last_of(log, name));
        let (done, others) = (done.ok_or("no count")?, others.ok_or("no count")?);
        println!("  TLBIs of pages: {done} without leaving the unit, {others} by the long way");
        if (done + others) < others * PART || done == 0 {
            return Err(format!("{others} TLBIs of pages left the unit, and {done} didn't").into());
        }
        Ok(())
    }

    /// Whether the monitor has no lock for long in work that nobody waits for: whoever wants it stands meanwhile. Names the places that have.
    fn holds_are_short(log: &str) -> Result<(), Error> {
        /// The host may take the CPU away in any hold, which the monitor doesn't always know. In `in-use` a place that had the lock 176,000
        /// times had it for long 11 times by that, and 264 to 951 times as it went through each unit with the lock.
        const CHANCE: u64 = 100;
        let Some((_, last)) = log.rsplit_once("pairs of places") else {
            return Err("no count of holds".into());
        };
        let is_long = |line: &&str| {
            let spare = line.split_once("in spare work ").map(|(_, its)| its);
            let long = spare.and_then(|its| its.split_once(" of ")?.0.parse::<u64>().ok());
            long.is_some_and(|long| long > CHANCE)
        };
        let holds = last
            .lines()
            .filter_map(|line| line.split_once("counts: held: "));
        let long: Vec<&str> = (holds.map(|(_, line)| line.trim()))
            .filter(is_long)
            .collect();
        if long.is_empty() {
            return Ok(());
        }
        Err(format!("spare work holds locks for long: {}", long.join("; ")).into())
    }

    /// Whether units go by their age or for the place that they take themselves, and no more for that than it takes.
    fn makes_room_sparingly(log: &str) -> Result<(), Error> {
        /// Of so many that go, at most one may go for a block of its gates or guesses.
        const BLOCKS: u64 = 100;
        /// So many go as they lay in the way: 682 on the day this was written, and 1,389 as each search for a place began behind the last unit that
        /// had gone for the one before, and not behind the place itself.
        const MOST: u64 = 1_000;
        let (_, said) = log
            .rsplit_once(" soon: [[")
            .ok_or("no count of what came again")?;
        let said = said.split("]]").next().unwrap_or_default();
        let counts: Vec<u64> = said
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|count| count.parse().ok())
            .collect();
        let &[oldest, its, in_the_way, that, by_block, those] = &counts[..] else {
            return Err(format!("no counts of what came again: {said}").into());
        };
        println!(
            "  came again soon: {its} of {oldest} that nobody had used for longest, {that} of {in_the_way} that lay in the way, {those} of {by_block} of which only a block did"
        );
        let all = oldest + in_the_way + by_block;
        if in_the_way == 0 {
            return Err("nothing lay in the way, so this says nothing".into());
        }
        if by_block * BLOCKS > all || in_the_way > MOST {
            return Err(format!("of {all} units that went, {by_block} went for a block, and {in_the_way} lay in the way").into());
        }
        Ok(())
    }

    /// As the linker made it, or flat already.
    fn monitor(file: &str) -> Result<Vec<u8>, Error> {
        let bytes = std::fs::read(Path::new(file)).map_err(|error| format!("{file}: {error}"))?;
        Ok(if bytes.starts_with(b"\x7fELF") {
            flat(&bytes)?
        } else {
            bytes
        })
    }

    /// The file of `bare`.
    struct Programs {
        file: Vec<u8>,
        /// Their kernel has 48 bits of address, and so a wide machine.
        is_wide: bool,
    }

    /// Where a case runs.
    #[derive(Clone, Copy)]
    struct Place<'a> {
        monitor: &'a [u8],
        /// The host has only small ones for the ARM memory.
        small_pages: bool,
        /// The same for the monitor's memory, or large ones wherever it can. If `None`, what the host does by itself.
        small_code: Option<bool>,
        /// Its self-tests do as an x86-64 kernel what the ARM programs do.
        is_x86: bool,
        /// The translation file, and for a new one the seconds of rest in the case and behind it.
        store: Option<(&'a Path, Option<u64>)>,
        /// It has a vCPU of its own for work that can wait.
        has_own: bool,
        /// The host gives up what it has of that all the time.
        forgotten: bool,
    }

    /// Where the translation file of a monitor is meanwhile.
    fn store(which: usize) -> PathBuf {
        std::env::temp_dir().join(format!("case-{}-{which}.store", std::process::id()))
    }

    /// What a start is to tell.
    #[derive(Clone, Copy)]
    enum Look {
        Times,
        /// And what the CPU counts, from this turn on.
        Cpu(usize),
        /// And what the monitor counts, with who worked and who waited.
        Whose,
    }

    struct Told {
        console: String,
        log: String,
        timeline: Vec<u8>,
        /// The parts of a case, if the monitor counts, with who worked and who waited.
        whose: Vec<(String, Option<Whose>)>,
        counted: Vec<Counted>,
    }

    /// What a turn counted of a part of a case, in the vCPU that tells of it.
    struct Counted {
        part: String,
        /// How often the part was done meanwhile.
        times: f64,
        turn: usize,
        of: Vec<u64>,
        /// The same in all vCPUs together, if there are others.
        all: Option<Vec<u64>>,
    }

    /// What is counted in a turn.
    fn events(turn: usize) -> impl Iterator<Item = (&'static str, u64)> {
        let some = BY_TURNS[turn % BY_TURNS.len()];
        ALWAYS.into_iter().chain(some)
    }

    fn numbers(turn: usize, rings: u64) -> Vec<u64> {
        events(turn).map(|(_, number)| number | rings).collect()
    }

    fn run(
        place: Place<'_>,
        programs: &Programs,
        number: usize,
        case: &Case,
        look: Look,
        rings: u64,
    ) -> Result<Told, Error> {
        let (mut part, mut turn, mut counted) = (None, 0, Vec::new());
        let mut whose = Vec::new();
        let mut begun = false;
        let others = |control: &Control, turn| {
            let several = case.cpus > 1;
            several.then(|| control.others(&numbers(turn, rings)))?
        };
        let mut machine = Machine::new(place.monitor.to_vec()).listen(|line, control| {
            let first = match look {
                Look::Times => return,
                Look::Cpu(first) => Some(first),
                Look::Whose => None,
            };
            let Some(first) = first else {
                if let Some(name) = line.strip_prefix("begin ") {
                    part = Some(name.to_owned());
                } else if line.starts_with("end ")
                    && let Some(name) = part.take()
                {
                    whose.push((name, Whose::read(&control.timeline())));
                }
                return;
            };
            if let Some(name) = line.strip_prefix("begin ") {
                turn = first;
                begun = others(control, turn).is_some();
                part = control
                    .count(&numbers(turn, rings))
                    .then(|| name.to_owned());
            } else if line.starts_with("skip ") && part.is_some() {
                // The same events from nothing.
                begun = others(control, turn).is_some();
                if !control.count(&numbers(turn, rings)) {
                    part = None;
                }
            } else if let Some((mark @ ("turn" | "end"), times)) = line.split_once(' ') {
                let Some(name) = part.take() else { return };
                let of = control.counts();
                let its = others(control, turn + 1);
                // Those of vCPUs that weren't told to count when the turn began are of something else.
                let answered = its.is_some();
                let its = its.filter(|_| begun);
                begun = answered;
                if let (Some(of), Ok(times)) = (of, times.parse()) {
                    let all = its.map(|its| its.iter().zip(&of).map(|(a, b)| a + b).collect());
                    counted.push(Counted {
                        part: name.clone(),
                        times,
                        turn,
                        of,
                        all,
                    });
                }
                turn += 1;
                if mark == "turn" && control.count(&numbers(turn, rings)) {
                    part = Some(name);
                }
            }
        });
        if let Look::Cpu(turn) = look {
            machine.count = numbers(turn, rings);
        }
        machine.cpus = case.cpus;
        machine.own_cpu = place.has_own;
        machine.small_pages = place.small_pages;
        machine.small_own_pages = place.small_code;
        machine.store = place.store.map(|(store, _)| store.to_owned());
        machine.forgets = place.forgotten.then_some(Duration::from_millis(50));
        // It asks what a disk costs, and a real one takes another time each time.
        let asks_a_disk = case.name == "sparse" && place.store.is_some();
        machine.disk_takes = asks_a_disk.then_some(Duration::from_micros(100));
        machine.ram = Span {
            at: RAM,
            len: FAR + FAR_LEN - RAM,
        };
        machine.load.push((LOAD, programs.file.clone()));
        if programs.is_wide {
            machine.wide = Wide::Always;
        }
        machine.arm_entry = LOAD;
        machine.arm_x0 = (PROGRAMS.len() + number) as u64;
        if place.is_x86 {
            machine.arm_entry = SELFTEST;
            machine.arm_x0 = *case.x86.first().ok_or("no x86-64 kernel does this case")?;
        }
        if let Some((store, Some(rest))) = place.store {
            std::fs::File::create(store)?;
            machine.arm_x0 |= rest << RESTS_AT;
        }
        let whole = matches!(look, Look::Whose);
        if whole {
            machine.arm_x0 |= COUNTED << 32;
        }
        // A monitor that counts takes 32 MiB for its timeline, and is to keep as much code as others.
        let heap = case.room.max(256) + if whole { 32 } else { 0 };
        machine.heap = machine.heap.max(heap << 20);
        let limit = if ["full", "rush", "day"].contains(&case.name) {
            240
        } else {
            60
        };
        machine.limit = Duration::from_secs(limit);
        let outcome = machine.run()?;
        if outcome.end != End::Off {
            let (end, log, cpus) = (outcome.end, outcome.log, outcome.cpus);
            return Err(format!("ended by {end:?}\n{}\n{log}{cpus}", outcome.console).into());
        }
        if let Some([large, small]) = outcome.code {
            let of = (large + small) as f64;
            if (large as f64) < LARGE_CODE * of || large == 0 {
                return Err(format!(
                    "the monitor leads to {} KiB of code by entries of 2 MiB and to {} KiB by entries of 4 KiB: a host's large pages are of no use to it",
                    large >> 10,
                    small >> 10
                )
                .into());
            }
        }
        for line in outcome.log.lines() {
            if line.contains("more is known of how") {
                println!("  {line}");
            }
        }
        // The last one has all.
        if let Some(line) = (outcome.log.lines()).rfind(|line| line.contains("regions: at ")) {
            // There is none where the job has no thread for it.
            let has_own = outcome.log.contains("has a vCPU of its own");
            let which = if has_own { "own vCPU" } else { "without" };
            println!("  {which}: {line}");
        }
        let fates = outcome
            .log
            .lines()
            .rev()
            .filter(|line| line.contains("fates: at "));
        for line in fates.take(2) {
            println!("  {line}");
        }
        if place.forgotten {
            let (times, long) = outcome.waits;
            let ran = outcome.ran;
            println!("  vCPUs waited {times} times for the disk, {long:?} of {ran:?}");
        }
        for line in outcome
            .log
            .lines()
            .filter(|line| line.contains("of the translation file:"))
        {
            println!("  {line}");
        }
        // The x86-64 kernel has nothing but the monitor's log.
        let console = if place.is_x86 {
            outcome.log.clone()
        } else {
            outcome.console
        };
        Ok(Told {
            console,
            log: outcome.log,
            timeline: outcome.timeline,
            whose,
            counted,
        })
    }

    /// A part of a case and its time, if the line says one.
    fn timed(line: &str) -> Option<(&str, f64)> {
        let (name, rest) = line.rsplit_once(": ")?;
        Some((name, rest.split(" ns").next()?.parse().ok()?))
    }

    /// Each monitor is started once a round, without counting, and each round begins with another one. A host with other work has another speed each
    /// minute, so a time is compared with the first monitor's in the same round. That one may be given several times, as a control: a part is only
    /// called slower or faster than it if it is so against each of them. One of the others that falls is said and left out from there on.
    /// With `fills` a round goes before them that counts for nothing: it fills each one's translation file.
    fn by_rounds(
        files: &[&str],
        monitors: &[Vec<u8>],
        rounds: usize,
        case: &str,
        fills: bool,
        start: impl Fn(usize) -> Result<Told, Error>,
    ) -> Result<usize, Error> {
        if rounds == 0 || monitors.len() < 2 {
            return Err("rounds are of two monitors or more".into());
        }
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo")?;
        let cpu = (cpuinfo.lines())
            .find_map(|line| line.strip_prefix("model name")?.split_once(": "))
            .map_or("?", |(_, name)| name);
        let mut names: Vec<String> = Vec::new();
        let mut times: BTreeMap<(String, usize), Vec<f64>> = BTreeMap::new();
        let last = monitors.len() - 1;
        let mut gone: Vec<&Vec<u8>> = Vec::new();
        for round in 0..rounds + usize::from(fills) {
            for which in (0..monitors.len()).map(|place| (round + place) % monitors.len()) {
                let monitor = &monitors[which];
                if gone.contains(&monitor) {
                    continue;
                }
                let told = match start(which) {
                    Ok(told) => told,
                    Err(error) => {
                        // An old one may have a fault that is mended by now, and then says nothing of this tree's.
                        let is_last = *monitor == monitors[last];
                        let word = if is_last { "over" } else { "fell" };
                        let error = error.to_string();
                        println!(
                            "SPEED {word} {case} | {} | round {} | {cpu} | {}\n{error}",
                            error.lines().next().unwrap_or_default(),
                            round + 1,
                            files[which]
                        );
                        if is_last {
                            return Ok(1);
                        }
                        gone.push(monitor);
                        continue;
                    }
                };
                if fills && round == 0 {
                    // What it left in its translation file is what the others begin with.
                    continue;
                }
                for (name, time) in told.console.lines().filter_map(timed) {
                    if !names.iter().any(|known| known == name) {
                        names.push(name.to_owned());
                    }
                    let its = times.entry((name.to_owned(), which)).or_default();
                    its.push(time);
                }
            }
        }
        let is_first = |which: &usize| monitors[*which] == monitors[0];
        for name in &names {
            let compared = |which: usize, other: usize| {
                let its = |which| times.get(&(name.clone(), which));
                against(its(which)?, its(other)?, rounds)
            };
            let controls: Vec<_> = (0..monitors.len()).filter(is_first).collect();
            let control = controls.get(1).and_then(|&which| compared(which, 0));
            let control = control.map_or("none".into(), |(by, _)| format!("x{by:.2}"));
            for which in (0..monitors.len()).filter(|which| !is_first(which)) {
                let beside = controls.iter().map(|&control| compared(which, control));
                let Some(all) = beside.collect::<Option<Vec<_>>>() else {
                    continue;
                };
                let (by, more) = all[0];
                let word = word(&all, rounds);
                println!(
                    "SPEED {word} {case} | {name} | x{by:.2} | {more} of {rounds} rounds | control {control} | {cpu} | {}",
                    files[which]
                );
            }
        }
        // Of this tree's, which is the last.
        let middles = names.iter().filter_map(|name| {
            let mut its = times.get(&(name.clone(), last))?.clone();
            its.sort_by(f64::total_cmp);
            Some((name.as_str(), its[its.len() / 2]))
        });
        let took: Vec<_> = middles.collect();
        let kept = best::of(include_str!("best.txt"), case);
        let lines = best::beside(&kept, &took);
        for (word, line) in &lines {
            println!("SPEED {word} {case} | {line} | {cpu} | {}", files[last]);
        }
        Ok(lines.iter().filter(|(word, _)| *word == "over").count())
    }

    /// The places take turns, and the middle of each one's starts counts.
    fn compare(
        files: &[String],
        places: &[Place<'_>],
        counts_too: bool,
        run: impl Fn(Place<'_>, usize) -> Result<Told, Error>,
    ) -> Result<(), Error> {
        let (mut names, mut times) = (Vec::new(), BTreeMap::new());
        let mut counts = Counts::default();
        for start in 0..STARTS {
            for (which, &place) in places.iter().enumerate() {
                let Told {
                    console, counted, ..
                } = run(place, start * NEXT_START)?;
                let mut sums: BTreeMap<_, (f64, f64)> = BTreeMap::new();
                for Counted {
                    part,
                    times,
                    turn,
                    of,
                    all,
                } in counted
                {
                    for (whose, of) in [(false, Some(of)), (true, all)] {
                        for ((event, _), count) in events(turn).zip(of.unwrap_or_default()) {
                            let sum = sums.entry((part.clone(), whose, event)).or_default();
                            *sum = (sum.0 + count as f64, sum.1 + times);
                        }
                    }
                }
                for ((part, whose, event), (count, times)) in sums {
                    let its: &mut BTreeMap<_, Vec<_>> =
                        counts.entry((part, which, whose)).or_default();
                    its.entry(event).or_default().push(count / times);
                }
                for line in console
                    .lines()
                    .filter(|line| !MARKS.iter().any(|mark| line.starts_with(mark)))
                {
                    let Some((name, time)) = timed(line) else {
                        // A monitor with self-tests says more than its times.
                        if !place.is_x86 {
                            println!("  {line}");
                        }
                        continue;
                    };
                    if !names.iter().any(|known| known == name) {
                        names.push(name.to_owned());
                    }
                    let its: &mut Vec<f64> = times.entry((name.to_owned(), which)).or_default();
                    its.push(time);
                }
            }
        }
        if files.len() > 1 {
            for (which, file) in files.iter().enumerate() {
                println!("  {}: {file}", which + 1);
            }
        }
        for name in &names {
            print!("  {name:56}");
            let mut first = None;
            for which in 0..places.len() {
                let Some(its) = times.get_mut(&(name.clone(), which)) else {
                    print!("{:>36}", "nothing");
                    continue;
                };
                its.sort_by(f64::total_cmp);
                let middle = its[its.len() / 2];
                let (least, most) = (its[0], its[its.len() - 1]);
                let first = *first.get_or_insert(middle);
                print!("{middle:10.1} ns ({least:.1} to {most:.1})");
                if which > 0 {
                    print!(" x{:.2}", middle / first);
                }
            }
            println!();
        }
        if counts_too {
            tell_counts(&names, &counts);
        }
        Ok(())
    }

    /// For each time that something was done, a number from each start, by the part, the monitor, whether it is of all vCPUs
    /// together or of the one that tells, and the name of what was counted.
    type Counts = BTreeMap<(String, usize, bool), BTreeMap<&'static str, Vec<f64>>>;

    /// What the CPU counted, below the times.
    fn tell_counts(names: &[String], counts: &Counts) {
        if counts.is_empty() {
            println!("  This KVM gives a guest no counters, or none that are like AMD's.");
            return;
        }
        let events = ALWAYS.iter().chain(BY_TURNS.iter().flatten());
        let columns: Vec<_> = events.map(|(name, _)| *name).collect();
        print!("  {:40}", "what the CPU counted, for each");
        for name in &columns {
            print!(" {name:>9}");
        }
        println!();
        for name in names {
            for ((_, which, all), its) in counts.iter().filter(|((part, ..), _)| part == name) {
                let whose = if *all {
                    "     all vCPUs together".to_owned()
                } else {
                    format!("{}: {name}", which + 1)
                };
                if whose.len() > 40 {
                    print!("  {whose}\n  {:40}", "");
                } else {
                    print!("  {whose:40}");
                }
                let mut spreads = format!("  {:40}", "     from the least to the most, in %");
                for column in &columns {
                    let mut all = its.get(column).cloned().unwrap_or_default();
                    all.sort_by(f64::total_cmp);
                    let (middle, spread) = match *all {
                        [] => ("-".into(), "-".into()),
                        _ if all[all.len() / 2] < 1.0 => {
                            (format!("{:.2}", all[all.len() / 2]), "-".into())
                        }
                        _ => {
                            let middle = all[all.len() / 2];
                            let digits = if middle < 100.0 { 2 } else { 0 };
                            let spread = (all[all.len() - 1] - all[0]) / middle * 100.0;
                            (format!("{middle:.digits$}"), format!("{spread:.0}"))
                        }
                    };
                    print!(" {middle:>9}");
                    spreads += &format!(" {spread:>9}");
                }
                println!("\n{spreads}");
                tell_idle(its);
            }
        }
    }

    /// What kept the CPU from doing more: it was not saturated, or worked for nothing.
    fn tell_idle(its: &BTreeMap<&'static str, Vec<f64>>) {
        let middle = |name: &str| -> Option<f64> {
            let mut all = its.get(name)?.clone();
            all.sort_by(f64::total_cmp);
            all.get(all.len() / 2).copied()
        };
        let share = |name, of: f64| middle(name).map(|count| count / of * 100.0);
        let Some(cycles) = middle("cycles").filter(|&cycles| cycles > 0.0) else {
            return;
        };
        let tell = |share: Option<f64>| share.map_or("-".into(), |share| format!("{share:.1}"));
        let idle = share("idle", cycles);
        let (none, load) = (share("none", cycles), share("load", cycles));
        let other = idle
            .zip(none)
            .zip(load)
            .map(|((idle, none), load)| idle - none - load);
        println!(
            "       nothing was done in {} % of the cycles: {} had no instructions, {} waited for a load, {} for anything else",
            tell(idle),
            tell(none),
            tell(load),
            tell(other)
        );
        let slots = cycles * SLOTS;
        let (sent, retired) = (share("sent", slots), share("retired", slots));
        println!(
            "       of all that it could have done, {} % was done, {} was done for nothing behind a wrong guess, {} had no instructions, {} no room, {} was the other thread's",
            tell(retired),
            tell(sent.zip(retired).map(|(sent, retired)| sent - retired)),
            tell(share("no code", slots)),
            tell(share("no room", slots)),
            tell(share("other's", slots))
        );
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    on_kvm::main()
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("this needs Linux on x86-64");
}
