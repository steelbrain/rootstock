//! ARM guests in the machine: `cargo xtask vm` builds the monitor and the programs of `bare`, and runs these.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[cfg(test)]
mod counters;
#[cfg(test)]
mod judge;
#[cfg(test)]
mod tests {
    use crate::counters;
    use crate::judge::{self, file, heap, of_program};
    use abi::{Registers, Span};
    use bare::{CASES, COMPARED, ENGINE, LOAD, PROGRAMS, Program, RAM, RAM_LEN, RESTS_AT};
    use image::Image;
    use run_vm::{Control, End, Linux, Machine, Outcome, Saved, Wide, flat};
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::{Read as _, Write as _};
    use std::ops::RangeInclusive;
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::{Duration, Instant};

    /// Programs of which the monitor cannot do everything yet. Where each stops is told, and is no failure.
    ///
    /// `regions`: programs whose tables differ in pages that are global share units and lookup entries for them,
    /// and so run each other's code.
    const NOT_YET: &[&str] = &[];
    /// What the monitor says of a machine that its kernel has made a wide one.
    const WIDENED: &str = "the machine goes on as a wide one";
    /// And of one whose kernel has a page where programs begin.
    const MOVED: &str = "the machine goes on in the second layout";

    /// Whether there are machines with another CPU than the host's, and such as macOS's. The one that is made in QEMU has the host's CPU, and
    /// its firmware is where Linux has it.
    fn has_other_machines() -> bool {
        std::env::var_os("ROOTSTOCK_QEMU").is_none()
    }

    /// Where a program's run is not what the chip's was, as text.
    fn run(
        monitor: &[u8],
        programs: &[u8],
        number: usize,
        program: &Program,
        set: impl FnOnce(&mut Machine<'_>),
    ) -> Option<String> {
        run_heard(monitor, programs, number, program, set, |_, _| ())
    }

    /// The same, and `listen` hears each line it writes.
    fn run_heard(
        monitor: &[u8],
        programs: &[u8],
        number: usize,
        program: &Program,
        set: impl FnOnce(&mut Machine<'_>),
        listen: impl FnMut(&str, &Control) + Send,
    ) -> Option<String> {
        run_told(monitor, programs, number, program, set, listen).0
    }

    /// The same, and what the monitor told.
    fn run_told(
        monitor: &[u8],
        programs: &[u8],
        number: usize,
        program: &Program,
        set: impl FnOnce(&mut Machine<'_>),
        listen: impl FnMut(&str, &Control) + Send,
    ) -> (Option<String>, String) {
        let mut machine = of_program(monitor, programs, number, program).listen(listen);
        set(&mut machine);
        let begins_wide = matches!(machine.wide, Wide::Always | Wide::Second);
        let outcome = machine.run().unwrap();
        println!("{}: {:?}", program.name, outcome.took);
        regions(&outcome.log);
        let is_wide = begins_wide || outcome.log.contains(WIDENED);
        let wrong = judge::judge(program, &outcome, is_wide);
        (wrong, outcome.log)
    }

    fn judge(program: &Program, outcome: &Outcome) -> Option<String> {
        regions(&outcome.log);
        judge::judge(program, outcome, false)
    }

    /// Where a translation file of 32 MiB has its first batch: behind two heads, and 5 and 128 blocks for the table.
    const FIRST: usize = 135 * 4096;

    /// The batches in a translation file.
    fn batches(path: &Path) -> Vec<u8> {
        let mut bytes = std::fs::read(path).unwrap();
        let end = bytes.iter().rposition(|byte| *byte != 0).unwrap_or(0) + 1;
        bytes.truncate(end.next_multiple_of(4096));
        let first = bytes
            .chunks(4096)
            .position(|block| block.starts_with(b"rootstk"));
        bytes.split_off(first.map_or(bytes.len(), |first| first * 4096))
    }

    /// A translation file's bytes.
    struct Whole(Vec<u8>);

    impl cache::store::File for Whole {
        fn size(&self) -> usize {
            self.0.len()
        }

        fn read(&self, at: usize, to: &mut [u8]) -> bool {
            let bytes = at.checked_add(to.len());
            let bytes = bytes.and_then(|end| self.0.get(at..end));
            bytes.inspect(|bytes| to.copy_from_slice(bytes)).is_some()
        }
    }

    /// The units in a translation file that were made as somebody needed them, by its batches: `cache`'s `store.rs` has their form. What
    /// was made with more care, and what is known of pages, is not in it.
    #[derive(Default)]
    struct Translated {
        /// So many bytes of the batches were read.
        read: usize,
        /// The words that a page's units are entered at, by the page's digest and its context.
        words: BTreeMap<Vec<u8>, BTreeSet<u32>>,
    }

    impl Translated {
        /// Reads what came since. Returns the bytes of units, and how many units came again: the file had one for each of their words. Where
        /// an idle vCPU has made all of a page's units anew, those before are no longer there.
        fn read(&mut self, path: &Path) -> (usize, usize) {
            // A monitor compares the sums, and makes what isn't as it was written once more. A machine that ended or was suspended leaves none of that.
            let (records, torn) = cache::store::torn(&Whole(std::fs::read(path).unwrap()));
            assert!(torn.is_empty(), "of {records} records: {torn:?}");
            let mut bytes = batches(path);
            // The last units may end in zeros.
            bytes.resize(bytes.len() + 4096, 0);
            self.take(&bytes).unwrap()
        }

        fn take(&mut self, bytes: &[u8]) -> Result<(usize, usize), String> {
            const QUICK: u8 = 0;
            const ANEW: u8 = 3;
            let (mut len, mut again) = (0, 0);
            while let Some(head) = bytes.get(self.read..self.read + 80) {
                let batch = self.read;
                if !head.starts_with(b"rootstk") {
                    self.read += 4096;
                    continue;
                }
                let number = |of: &[u8], at: usize| {
                    let four = of[at..at + 4].try_into().unwrap();
                    u32::from_le_bytes(four) as usize
                };
                let rows = batch + 80;
                let mut end = rows + 40 * number(head, 64);
                let rows = bytes.get(rows..end);
                let rows = rows.ok_or_else(|| format!("the batch at {batch} has no end"))?;
                for (n, row) in rows.chunks(40).enumerate() {
                    let from = end;
                    end += number(row, 20);
                    let kind = row[28];
                    if kind != QUICK && kind != ANEW {
                        continue;
                    }
                    let odd = || format!("the batch at {batch}: its record {n} is no units");
                    let record = Arc::new(bytes.get(from..end).ok_or_else(odd)?.to_vec());
                    let there = self
                        .words
                        .entry([&row[..8], &row[16..20]].concat())
                        .or_default();
                    if kind == ANEW {
                        there.clear();
                    }
                    let mut taken = 0;
                    for unit in Image::all_of(&record, 0) {
                        taken += unit.bytes().len();
                        let words: Vec<u32> = unit.entries().collect();
                        let had = words.iter().all(|word| there.contains(word));
                        again += usize::from(kind == QUICK && had);
                        there.extend(words);
                    }
                    if taken != record.len() || taken == 0 {
                        return Err(odd());
                    }
                    len += if kind == QUICK { taken } else { 0 };
                }
                self.read = end.next_multiple_of(4096);
            }
            Ok((len, again))
        }

        /// How many units may come again: one for each hundred words. Some always do, as two vCPUs make one at the same time. On a full host a
        /// machine that was suspended twelve times has had 89 with 63,000 words, and one whose monitor finds nothing in the file 1,800.
        fn may_come_again(&self) -> usize {
            self.words.values().map(BTreeSet::len).sum::<usize>() / 100
        }
    }

    #[test]
    fn a_translation_file_with_a_batch_that_is_short_or_odd_is_told_of() {
        let take = |rows: u32, len: u32| {
            let mut bytes = vec![0; 8192];
            bytes[4096..4103].copy_from_slice(b"rootstk");
            bytes[4096 + 64..][..4].copy_from_slice(&rows.to_le_bytes());
            bytes[4096 + 80 + 20..][..4].copy_from_slice(&len.to_le_bytes());
            Translated::default().take(&bytes)
        };
        assert_eq!(take(0, 0), Ok((0, 0)));
        let short = Err("the batch at 4096 has no end".to_owned());
        assert_eq!(take(1000, 0), short);
        assert_eq!(take(u32::MAX, 0), short);
        let odd = Err("the batch at 4096: its record 0 is no units".to_owned());
        for len in [0, 100, 5000, u32::MAX] {
            assert_eq!(take(1, len), odd, "{len}");
        }
    }

    /// Whether a machine that ended has left all its units in the translation file, by what its monitor says.
    fn has_left_all(log: &str) -> bool {
        log.contains("of the translation file: ") && !log.contains("NOT ALL units")
    }

    /// How many records of units a translation file has more than once, by the same bytes for the same page. A region may be written again: it is
    /// made along the way that is hot now, which may be the one before the last.
    fn written_twice(path: &Path) -> usize {
        const NOT: [u8; 3] = [2, 3, 4];
        let bytes = batches(path);
        let number = |at: usize| {
            let four = bytes.get(at..at + 4).map(|four| four.try_into().unwrap());
            four.map_or(0, u32::from_le_bytes) as usize
        };
        let (mut seen, mut twice) = (BTreeSet::new(), 0);
        let starts = (0..bytes.len()).step_by(4096);
        for at in starts.filter(|&at| bytes[at..].starts_with(b"rootstk")) {
            let mut from = at + 80 + 40 * number(at + 64);
            for row in (at + 80..from).step_by(40) {
                let to = from + number(row + 20);
                let (Some(page), Some(ctx), Some(kind), Some(record)) = (
                    bytes.get(row..row + 8),
                    bytes.get(row + 16..row + 20),
                    bytes.get(row + 28),
                    bytes.get(from..to),
                ) else {
                    break;
                };
                let is_new = NOT.contains(kind) || seen.insert((page, ctx, *kind, record));
                twice += usize::from(!is_new);
                from = to;
            }
        }
        assert!(!seen.is_empty(), "no record was found");
        twice
    }

    /// Has a translation file with other bytes in place of its first batches.
    fn put(path: &Path, bytes: &[u8]) {
        use std::os::unix::fs::FileExt;
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.write_all_at(bytes, FIRST as u64).unwrap();
    }

    /// Runs one of the ARM programs with a translation file and returns what batches are there then.
    fn kept(monitor: &[u8], path: &Path, set: impl FnOnce(&mut Machine<'_>)) -> Vec<u8> {
        kept_told(monitor, path, set).0
    }

    /// The same, and what the monitor told.
    fn kept_told(
        monitor: &[u8],
        path: &Path,
        set: impl FnOnce(&mut Machine<'_>),
    ) -> (Vec<u8>, String) {
        let programs = file("ROOTSTOCK_BARE");
        let (number, program) = (0..)
            .zip(PROGRAMS)
            .find(|(_, program)| program.name == "exceptions")
            .unwrap();
        let set = |machine: &mut Machine<'_>| {
            machine.store = Some(path.to_path_buf());
            machine.store_len = 32 << 20;
            set(machine);
        };
        let (wrong, log) = run_told(monitor, &programs, number, program, set, |_, _| ());
        assert_eq!(wrong, None);
        (batches(path), log)
    }

    /// Cycles, instructions and mispredicted branches of a program, from one of its lines to the next. Where the host's
    /// KVM gives a guest no counters, there is nothing to look at.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: it counts no events"]
    fn a_vcpu_tells_at_each_line_what_it_has_counted() {
        let (number, program) = (0..)
            .zip(PROGRAMS)
            .find(|(_, program)| program.name == "exceptions")
            .unwrap();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let mut counted = Vec::new();
        let set = |machine: &mut Machine<'_>| machine.count = vec![0x76, 0xc0, 0xc3];
        let listen = |_: &str, control: &Control| counted.push(control.counts());
        let programs = file("ROOTSTOCK_BARE");
        assert_eq!(
            run_heard(&monitor, &programs, number, program, set, listen),
            None
        );
        if counted.iter().all(Option::is_none) {
            println!("no counters here");
            return;
        }
        let counted: Vec<_> = counted.into_iter().map(Option::unwrap).collect();
        assert!(counted.len() > 10);
        for lines in counted.windows(2) {
            let [cycles, instructions, wrong] = [0, 1, 2].map(|n| lines[1][n] - lines[0][n]);
            assert!(cycles > 100 && instructions > 100, "{lines:?}");
            assert!(wrong < instructions, "{lines:?}");
        }
    }

    /// While four vCPUs work for the same words, one of them has the others' counts read, and what they are to count next set.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: it counts no events"]
    fn a_vcpu_hears_at_a_line_what_the_others_have_counted_since_the_last() {
        const EVENTS: [u64; 2] = [0x76, 0xc0];
        let (number, program) = (0..)
            .zip(PROGRAMS)
            .find(|(_, program)| program.name == "exclusives")
            .unwrap();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let mut counted = Vec::new();
        let set = |machine: &mut Machine<'_>| machine.count = EVENTS.to_vec();
        let listen = |_: &str, control: &Control| {
            counted.push((control.counts(), control.others(&EVENTS)));
        };
        let programs = file("ROOTSTOCK_BARE");
        assert_eq!(
            run_heard(&monitor, &programs, number, program, set, listen),
            None
        );
        if counted.iter().all(|(own, _)| own.is_none()) {
            println!("no counters here");
            return;
        }
        // One may be waiting to say something too, and answers to nobody meanwhile. Nor does one work that the host gives no CPU.
        let worked = |its: &&Vec<u64>| its.iter().all(|&count| count > 1000);
        let lines = counted.iter().filter_map(|(_, others)| others.as_ref());
        assert!(lines.filter(worked).count() >= 3, "{counted:?}");
    }

    fn new_path(name: &str) -> PathBuf {
        let name = format!("rootstock-{name}-{}", std::process::id());
        std::env::temp_dir().join(name)
    }

    /// A file that is on no disk, for as long as the first of these is there, and a path to it. No vCPU waits for a disk, so a start on a full host may
    /// find none of its units in a file that is on one, and makes them all.
    fn in_memory() -> (std::fs::File, PathBuf) {
        // SAFETY: the name ends with a zero, and it makes a new file.
        let fd = unsafe { libc::memfd_create(c"translations".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: the kernel just gave us this descriptor.
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let own = std::process::id();
        // QEMU is another process.
        (file, format!("/proc/{own}/fd/{fd}").into())
    }

    /// Translations are kept in a file, and any part of one is as good as a whole one.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn a_second_start_takes_its_code_from_the_translation_file() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let (_file, path) = in_memory();
        // A vCPU of the monitor's own makes regions here, and those are entered and left at places for which other units are made.
        let start = || kept(&monitor, &path, |machine| machine.own_cpu = false);
        let first = start();
        let mut file = Translated::default();
        let (once, _) = file.read(&path);
        assert!(once > 10_000, "{once} bytes");
        // What has been translated again would be added.
        let second = start();
        assert_eq!(second[..first.len()], first);
        let (added, _) = file.read(&path);
        assert!(added < once / 10, "{added} added to {once}");
        assert_eq!(written_twice(&path), 0);
        for part in 1..8 {
            let mut torn = first.clone();
            torn[first.len() * part / 8..].fill(0);
            put(&path, &torn);
            start();
        }
        // A bit here and there turned over.
        let mut damaged = first;
        damaged.iter_mut().step_by(1009).for_each(|byte| *byte ^= 1);
        put(&path, &damaged);
        start();
    }

    /// Has the head of a translation file say that the last four starts of a machine of the size of `machine`, with so many bytes of ARM memory more,
    /// came to `end` for want of room. What else is in the file stays.
    fn has_ended(path: &Path, machine: &Machine<'_>, more: u64, end: u16) {
        use cache::store::{Act, Identity, InMemory, Kept, PageDigest, Profile, Room, Sink};
        const LARGE: u64 = 2 << 20;
        let cpus = u64::from(machine.cpus);
        let [all, ram] =
            [machine.heap + machine.cache, machine.ram.len + more].map(|its| its / LARGE);
        let size = all | (cpus << 16) | (ram << 32);
        let nobodys = Identity {
            units: 0,
            settings: 0,
            cpu: 0,
            guest: 0,
        };
        let its = InMemory::new(machine.store_len as usize);
        let bytes = std::fs::read(path).unwrap();
        its.hand(Vec::from([Act::Write { to: 0, bytes }]));
        for _ in 0..4 {
            let kept = Kept::open(&its, nobodys, Room::of(1 << 20));
            // A file without anything has no head.
            let known = Profile::new(&[1; 8]).unwrap();
            kept.profiled(PageDigest(1), unit::Ctx(0), &known);
            kept.ended(size, end);
            assert!(kept.save());
        }
        let mut bytes = its.bytes();
        bytes.resize(machine.store_len as usize, 0);
        std::fs::write(path, bytes).unwrap();
    }

    /// How many MiB of its memory a monitor gave to translated code.
    fn for_code(log: &str) -> u64 {
        let (before, _) = log
            .split_once(" MiB of memory for translated code")
            .unwrap_or_else(|| panic!("it doesn't say: {log}"));
        let (_, mib) = before.rsplit_once(' ').unwrap();
        mib.parse().unwrap()
    }

    /// The head of a file says what the last starts came to that were short of room, and the monitor reads it before it has any memory.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: it decides how much memory the monitor has"]
    fn a_start_divides_its_memory_by_what_the_last_ones_with_its_file_came_to() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let (_file, path) = in_memory();
        // After four starts of a machine with so much more ARM memory that came to `end`.
        let code = |end: Option<u16>, more: u64| {
            let set = |machine: &mut Machine<'_>| {
                (machine.heap, machine.cache) = (160 << 20, 160 << 20);
                if let Some(end) = end {
                    has_ended(&path, machine, more, end);
                }
            };
            for_code(&kept_told(&monitor, &path, set).1)
        };
        let none = code(None, 0);
        let [few, many] = [400, 1200].map(|end| code(Some(end), 0));
        assert!(few > none + 8 && many + 8 < none, "{few} {none} {many}");
        assert_eq!(code(Some(1200), 2 << 20), none, "a machine of another size");
    }

    /// The state of a machine says nothing of its monitor's room, and by the time that it goes on other starts with its file may ask for another border.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: it decides how much memory the monitor has"]
    fn a_suspended_machine_goes_on_though_its_file_asks_for_another_border_by_then() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE");
        let (number, program) = (0..)
            .zip(PROGRAMS)
            .find(|(_, program)| program.name == "exceptions")
            .unwrap();
        let (_file, path) = in_memory();
        let machine = |end: u16| {
            let mut machine = of_program(&monitor, &programs, number, program);
            (machine.heap, machine.cache) = (160 << 20, 160 << 20);
            machine.store = Some(path.clone());
            machine.store_len = 32 << 20;
            has_ended(&path, &machine, 0, end);
            machine
        };
        let whole = machine(400).run().unwrap();
        assert_eq!(judge(program, &whole), None);
        for [before, after] in [[400, 1200], [1200, 400]] {
            // With what is in the file it may be over sooner than that.
            let halves = (1..).map(|half| whole.ran / 2_u32.pow(half));
            let mut suspended = halves.take(12).map(|after| {
                let mut machine = machine(before);
                machine.suspend = Some(after);
                machine.run().unwrap()
            });
            let suspended = suspended.find(|its| its.end == End::Suspended).unwrap();
            let mut second = machine(after);
            second.from = suspended.saved;
            let went_on = second.run().unwrap();
            assert_eq!(judge(program, &went_on), None, "{}", went_on.log);
            let [first, second] = [&suspended.log, &went_on.log].map(|log| for_code(log));
            assert!(first.abs_diff(second) > 16, "{first} and {second} MiB");
            assert_eq!(first > second, before < after);
        }
    }

    /// The largest file has a table of 1 GiB. None of it is there but what was written.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn a_translation_file_may_have_64_gib() {
        use std::os::unix::fs::MetadataExt;
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE");
        let (_file, path) = in_memory();
        let (number, program) = (0..)
            .zip(PROGRAMS)
            .find(|(_, program)| program.name == "exceptions")
            .unwrap();
        let start = || {
            let set = |machine: &mut Machine<'_>| {
                machine.store = Some(path.clone());
                machine.store_len = 64 << 30;
                machine.own_cpu = false;
            };
            let (wrong, log) = run_told(&monitor, &programs, number, program, set, |_, _| ());
            assert_eq!(wrong, None);
            println!("{log}");
            // Linux counts them by 512 bytes.
            std::fs::metadata(&path).unwrap().blocks() * 512
        };
        let once = start();
        assert!(once > 10_000, "{once} bytes");
        let added = start() - once;
        println!("{once} bytes, and {added} at the second start");
        assert!(added < once / 10, "{added} added to {once}");
    }

    /// However long the disk takes, a vCPU is out of the guest for one question at a time, and hears its interrupts between two. Here each read takes
    /// half a second, and nobody has any page in memory.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: it reads its files itself"]
    fn a_disk_that_takes_half_a_second_for_each_read_leaves_no_vcpu_deaf_for_as_long() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let (_file, path) = in_memory();
        kept(&monitor, &path, |_| ());
        let takes = Duration::from_millis(500);
        let slow = |machine: &mut Machine<'_>| machine.disk_takes = Some(takes);
        let (_, log) = kept_told(&monitor, &path, slow);
        let deaf = log
            .split_once("the longest that a vCPU heard nothing: ")
            .and_then(|(_, kinds)| kinds.split_once(" for the translation file"));
        let deaf: u64 = deaf
            .and_then(|(kinds, _)| kinds.rsplit(' ').next()?.parse().ok())
            .expect("the monitor says it");
        println!("{deaf} us at the most for the translation file");
        assert!(
            log.contains("one read of the translation file took"),
            "{log}"
        );
        assert!(Duration::from_micros(deaf) < takes / 2, "{log}");
    }

    /// A file goes by what makes its units, and by nothing else of the monitor: its text and its addresses are others here, and
    /// what it has is good for both. What another translator made, or this one for a CPU with other instructions or for macOS's
    /// machine and its register plan, is not taken, and is still there for those.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn a_translation_file_serves_each_translator_cpu_and_machine_with_its_own_code_alone() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let with = |from: &[u8], to: &[u8]| {
            let mut other = monitor.clone();
            let places = 0..=other.len() - from.len();
            let places: Vec<_> = places.filter(|&at| other[at..].starts_with(from)).collect();
            assert!(!places.is_empty());
            for at in places {
                other[at..][..from.len()].copy_from_slice(to);
            }
            other
        };
        let (_file, path) = in_memory();
        // What this counts is what each start writes as it runs, and a vCPU of the monitor's own would add to that by the clock.
        let told = |monitor: &[u8], path: &Path, set: fn(&mut Machine<'_>)| {
            kept_told(monitor, path, |machine| {
                machine.own_cpu = false;
                set(machine);
            })
        };
        let (first, log) = told(&monitor, &path, |_| ());
        let first = first.len();
        assert!(log.contains("the translation file: it is empty"), "{log}");
        let (_, sources) = log.split_once("units are made by ").unwrap();
        let sources = u64::from_str_radix(&sources[..16], 16).unwrap();
        // One that says something else, and one whose translator has other sources.
        let another_text = with(b"MiB of heap left", b"MiB of heap LEFT");
        let another = with(&sources.to_le_bytes(), &(sources ^ 1).to_le_bytes());
        let mut len = first;
        let mut added = |monitor: &[u8], set: fn(&mut Machine<'_>), says: &str| {
            let (now, log) = told(monitor, &path, set);
            assert!(log.contains(says), "{says}: {log}");
            let added = now.len() - std::mem::replace(&mut len, now.len());
            let of_the_file = log
                .lines()
                .find(|line| line.contains("of the translation file: "));
            println!("{added} bytes added to {first}, {says:?}: {of_the_file:?}");
            added
        };
        let without_sha = |machine: &mut Machine<'_>| machine.without_sha = true;
        let of_macos = |machine: &mut Machine<'_>| machine.firmware = (1 << 20, vec![0; 1 << 16]);
        let with_uefi = |machine: &mut Machine<'_>| machine.firmware = (0, vec![0; 1 << 16]);
        let [all, few] = [first * 9 / 10, first / 10];
        let same = "it was written by the same translator";
        assert!(added(&another_text, |_| (), same) < few, "another text");
        let cpu = "the CPU's features\n";
        if has_other_machines() {
            assert!(added(&monitor, without_sha, cpu) > all);
        }
        let sources = "other are the sources of what makes units";
        assert!(added(&another, |_| (), sources) > all);
        if has_other_machines() {
            // Its code has another size, so what it would write by itself is the measure.
            let (_file, alone) = in_memory();
            let whole = told(&monitor, &alone, of_macos).0.len();
            let settings = "the translator's settings";
            assert!(added(&monitor, of_macos, settings) > whole * 9 / 10);
            assert!(added(&monitor, |_| (), settings) < few);
        }
        // Each finds its own again, whoever wrote last.
        assert!(added(&monitor, |_| (), "") < few);
        assert!(added(&another, |_| (), "") < few);
        if has_other_machines() {
            assert!(added(&monitor, without_sha, "") < few);
            assert!(added(&another_text, of_macos, "") < few);
        }
        assert!(
            added(&monitor, with_uefi, "") < few,
            "Linux behind firmware"
        );
    }

    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn a_translation_file_is_the_users_alone_and_stays_as_long_as_it_is() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let path = new_path("limit");
        // A vCPU of the monitor's own writes more, by the clock, and one of its batches may leave no room for another in so small a file.
        let first = kept(&monitor, &path, |machine| machine.own_cpu = false);
        // A program that counts what units are like, for another target than the monitor.
        let mut units = 0;
        cache::store::units(&Whole(std::fs::read(&path).unwrap()), |_| units += 1);
        assert_ne!(units, 0);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_file(&path).unwrap();
        // There is room for what one CPU's start leaves and not for two, so the oldest batches go.
        let len = first.len() as u64 * 5 / 4 / 4096 * 4096;
        for start in 0..4 {
            let there = kept(&monitor, &path, |machine| {
                machine.own_cpu = false;
                machine.store_len = len;
                machine.without_sha = has_other_machines() && start % 2 == 1;
            });
            assert!(there.len() as u64 > len / 2, "{} of {len}", there.len());
            assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
        }
        std::fs::remove_file(path).unwrap();
        // One as long as the monitor can use, which takes little of the disk as long as there is little in it.
        let path = new_path("long");
        let written = || {
            let program = PROGRAMS
                .iter()
                .position(|program| program.name == "exceptions");
            let number = program.unwrap();
            let set = |machine: &mut Machine<'_>| {
                machine.store = Some(path.clone());
                machine.store_len = 64 << 30;
                machine.own_cpu = false;
            };
            let programs = file("ROOTSTOCK_BARE");
            assert_eq!(
                run(&monitor, &programs, number, &PROGRAMS[number], set),
                None
            );
            std::fs::metadata(&path).unwrap().blocks() * 512
        };
        let [once, again] = [written(), written()];
        assert!((first.len() as u64..1 << 20).contains(&once), "{once}");
        assert!(again - once < once / 4, "{again} after {once}");
        std::fs::remove_file(path).unwrap();
    }

    /// A program is at another distance from its libraries in each start, and its stubs lead there. A unit that knew the distance would be wrong in
    /// the next start, and all units of its page would go with it: a second start of macOS made 100,000 units instead of 20,000. Two libraries
    /// are as far from each other as before, so their stubs do go straight on.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn a_second_start_makes_next_to_no_unit_though_its_libraries_moved() {
        let (_file, path) = in_memory();
        let number = CASES.iter().position(|of| of.name == "imports").unwrap();
        // Units made, the stubs in libraries and in programs that lead far away, and of the units those made while the file was late with their
        // page.
        let start = || {
            let mut machine = Machine::new(flat(&file("ROOTSTOCK_MONITOR")).unwrap());
            machine.ram = Span {
                at: RAM,
                len: RAM_LEN,
            };
            machine.load.push((LOAD, file("ROOTSTOCK_BARE")));
            machine.arm_entry = LOAD;
            machine.arm_x0 = (PROGRAMS.len() + number) as u64;
            machine.store = Some(path.clone());
            let Outcome {
                end, console, log, ..
            } = machine.run().unwrap();
            assert_eq!(end, End::Off, "{console}\n{log}");
            let behind = |text: &str, what: &str| {
                let (_, told) = text.rsplit_once(what).unwrap();
                let number = told.split(|c: char| !c.is_ascii_digit()).next().unwrap();
                number.parse::<u64>().unwrap()
            };
            let far = "stubs that lead over 2 GiB away: ";
            let own = " in libraries, which go straight there, ";
            let (_, file) = log.rsplit_once("of the translation file: ").unwrap();
            let file = file.lines().next().unwrap();
            let (_, why) = file.split_once("why: ").unwrap();
            let [made, library, program] = ["made: ", far, own].map(|what| behind(&log, what));
            assert_eq!(behind(file, " dropped: "), 0, "{file}");
            let told = [made, library, program, behind(why, "late: ")];
            println!("units made, far stubs of libraries and of programs, late: {told:?} {file}");
            // A second start that lacks the first one's last units lacks what this says.
            let of_its_end = |line: &&str| {
                line.contains("NOT ALL units") || line.contains("late with something")
            };
            log.lines()
                .filter(of_its_end)
                .for_each(|line| println!("{line}"));
            told
        };
        let [first, second] = [start(), start()];
        // 1024 stubs of a program, and 1024 and 8192 of libraries.
        assert!(first[1] >= 9 << 10 && first[2] >= 1 << 10, "{first:?}");
        assert!(first[0] > 20 << 10, "{first:?}");
        assert!(second[0] < 200 + second[3], "{second:?}");
    }

    /// While a program has nothing to do, somebody asks which ways its branches take. The case runs its code again after a rest, and rests
    /// once more. By what is new the units are made anew. How much somebody gets done meanwhile hangs on the host: one start will do where there is
    /// a CPU for the vCPU, and on a full host (125 of 923 pages in the first start) the next ones go on where it stopped. What counts is that
    /// nothing is known of a page for the first time twice, and that it is found with its units then.
    ///
    /// Starts the case with rests of `rest` seconds until `ends` says so of how many starts there were, and of how many pages more was known in
    /// the last one.
    fn ways(rest: u64, ends: impl Fn(u32, u64) -> bool) {
        // The case has some 920 pages. An early look knows something of 126: where that is forgotten the next one has 995 for the first time.
        const PAGES: u64 = 950;
        let (_file, path) = in_memory();
        let number = CASES.iter().position(|of| of.name == "sides").unwrap();
        let (mut firsts, mut none, mut full, mut starts) = (0, 0, 0, 0);
        let mut makes_regions = false;
        loop {
            let begin = Instant::now();
            let mut machine = Machine::new(flat(&file("ROOTSTOCK_MONITOR")).unwrap());
            machine.ram = Span {
                at: RAM,
                len: RAM_LEN,
            };
            machine.load.push((LOAD, file("ROOTSTOCK_BARE")));
            machine.arm_entry = LOAD;
            machine.arm_x0 = (PROGRAMS.len() + number) as u64 | rest << RESTS_AT;
            machine.store = Some(path.clone());
            let outcome = machine.run().unwrap();
            assert_eq!(
                outcome.end,
                End::Off,
                "{}\n{}",
                outcome.console,
                outcome.log
            );
            makes_regions |= outcome.log.contains("regions: in all");
            let mut all_new = 0;
            for line in outcome.log.lines() {
                let Some((_, told)) = line.split_once("more is known of how ") else {
                    continue;
                };
                println!("{told}");
                let numbers = told.split(|c: char| !c.is_ascii_digit());
                let numbers = numbers.filter_map(|number| number.parse::<u64>().ok());
                let [new, _, first, _, without, no_room, ..] = numbers.collect::<Vec<_>>()[..]
                else {
                    panic!("{told}")
                };
                all_new += new;
                firsts += first;
                none += without;
                full += no_room;
            }
            starts += 1;
            println!(
                "start {starts}: more of {all_new} pages, {:?}",
                begin.elapsed()
            );
            if firsts >= 32 && ends(starts, all_new) {
                break;
            }
            assert!(starts < 16, "{firsts} pages: {}", outcome.log);
        }
        assert!(firsts < PAGES, "{firsts} pages");
        // Units of each of them had stops, and are kept. Some are not while the file is behind with what waits for it: then new units aren't kept, and
        // none are made anew for want of room either. On a full host 55 of 833 had none, with no room for 80.
        // The two needn't be the same pages, and the log doesn't tell them apart, so this is a loose bound then.
        assert!(
            none <= firsts / 20 + full,
            "{none} of {firsts} pages have no units, no room for {full}"
        );
        // Each start makes the quick units once more by whose places it entered and left its regions.
        assert!(makes_regions || written_twice(&path) == 0);
    }

    /// Only what goes another way than in the starts before adds to what is known, so they come to an end.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn the_ways_that_branches_take_are_known_at_the_next_start() {
        /// In seconds, as `noted::FIRST` in the monitor: so long after the start pages get stops, or as the first rest begins, and somebody
        /// looks twice as long after the last of them.
        const FIRST: u64 = 2;
        /// In which all pages get theirs. It took 0.4.
        const STOPS: u64 = 1;
        /// The code runs again behind the first rest, and the look comes in the second one. With rests of 3 a quick host had switched the machine
        /// off 0.2 seconds before it.
        const REST: u64 = (FIRST + STOPS + 2 * FIRST + 1).div_ceil(2);
        const _: () = assert!(REST > FIRST + STOPS);
        // The last start had next to nothing to add.
        ways(REST, |starts, all_new| starts > 1 && all_new < 64);
    }

    /// Somebody looks some 4 and 12 seconds after the first time that there was time for it. With these rests that is once before the code runs again
    /// and once behind it. An early look knows few ways, which may change nothing: 77 of 125 pages kept their units.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn the_ways_that_branches_take_are_new_once_to_who_looks_twice() {
        ways(8, |_, _| true);
    }

    /// What was hot in one start has its turn in the next before it is hot there, and what was made then is there with the units.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn what_was_hot_in_one_start_is_known_at_the_next() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE");
        let (_file, path) = in_memory();
        let is_hot = |program: &Program| program.name == "hot";
        let number = PROGRAMS.iter().position(is_hot).unwrap();
        for start in 0..2 {
            let mut machine = of_program(&monitor, &programs, number, &PROGRAMS[number]);
            machine.store = Some(path.clone());
            let outcome = machine.run().unwrap();
            assert_eq!(judge(&PROGRAMS[number], &outcome), None);
            let lines = || outcome.log.lines();
            // Only a monitor that makes second versions says so, and one that counts, which `cargo xtask vm` doesn't ask.
            let told = lines().rfind(|line| line.contains("of earlier starts "));
            let Some((_, told)) = told.and_then(|line| line.split_once("of earlier starts "))
            else {
                break;
            };
            println!("start {start}: {told}");
            let words = told.split_whitespace();
            let numbers: Vec<u64> = words.filter_map(|word| word.parse().ok()).collect();
            let [pages, regions, calls] = numbers[..] else {
                panic!("{told}")
            };
            // The first one may come to a page of this kind again too, with another address.
            assert!(pages > 0 || start == 0, "{told}");
            assert!(calls > 0 || start == 0, "{told}");
            // How often nothing else did hangs on what was sampled by then: 1 to 173 times in 40 starts, so it says nothing here.
            let noted = lines().rfind(|line| line.contains(" times the notes knew who calls"));
            println!("start {start}: {noted:?}");
            let (times, _) = noted.unwrap().split_once(" times the notes").unwrap();
            assert!(!times.ends_with("walks: 0"), "{times}");
            // By the counts these loops are seldom worth a region. The monitor of --better makes all that can be.
            assert!(
                regions > 0 || start == 0 || !outcome.log.contains(IN_ALL),
                "{told}"
            );
        }
    }

    /// What only a monitor of `--better` says, at its end.
    const IN_ALL: &str = "regions: in all ";

    /// What the monitors of `--better` say of better code in this process: how much they made, how often a vCPU was met in it, and
    /// how many of these monitors there were.
    static REGIONS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

    fn regions(log: &str) {
        // regions: in all 5 made of 9 ways, left by 7 interrupts, 1 faults and 0 others
        let line = log.lines().find_map(|line| line.split_once(IN_ALL));
        let Some((_, line)) = line else { return };
        REGIONS[2].fetch_add(1, Relaxed);
        println!("regions: in all {line}");
        let numbers: Vec<u64> = line
            .split_whitespace()
            .filter_map(|word| word.parse().ok())
            .collect();
        let [made, _, met @ ..] = &numbers[..] else {
            panic!("no numbers in {line}")
        };
        REGIONS[0].fetch_add(*made, Relaxed);
        REGIONS[1].fetch_add(met.iter().sum(), Relaxed);
    }

    /// Whether that is enough to say something of it. Any other monitor makes none.
    fn is_enough(least: u64) -> bool {
        let [made, met, monitors] = REGIONS.each_ref().map(|count| count.load(Relaxed));
        monitors == 0 || made >= least && met >= least
    }

    /// A test with `--better` that has run in no better code has said nothing of it.
    fn ran_in_regions(least: u64) {
        let [made, met, _] = REGIONS.each_ref().map(|count| count.load(Relaxed));
        println!("regions: {made} made, and vCPUs were met in them {met} times");
        assert!(is_enough(least), "it takes {least} of each");
    }

    /// Which of ARM's registers are always in one of the CPU's: those that macOS's programs use most, or Linux's, and more on a CPU with
    /// AVX-512. All units are made for one of these four, and what is right with one may be wrong with another.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Homes {
        MacOs,
        MacOsWithoutAvx512,
        Linux,
        /// Those of a wide machine, whose kernel has 48 bits of address, in the first layout or in the second.
        Wide,
        WideSecond,
    }

    impl Homes {
        /// Those to run the programs of a part with. What users run has macOS's, so these come with the monitor that is theirs or most like it.
        /// Every second part has a CPU without AVX-512 there too, as most users have.
        fn to_try(part: usize) -> &'static [Homes] {
            match (has_other_machines(), has_checks(), part % 2) {
                (false, ..) => &[Homes::Linux],
                (true, false, 1) => &[Homes::MacOs],
                (true, false, _) => &[Homes::MacOsWithoutAvx512],
                // `recode` and `remap`, `regions`, `exclusives` and those behind it, and all that aren't among the longest.
                (true, true, 9 | 11 | 13 | 15 | 17) => &[
                    Homes::MacOsWithoutAvx512,
                    Homes::Linux,
                    Homes::Wide,
                    Homes::WideSecond,
                ],
                (true, true, _) => &[Homes::MacOsWithoutAvx512, Homes::Linux],
            }
        }

        fn wide(self) -> Option<Wide> {
            match self {
                Homes::Wide => Some(Wide::Always),
                Homes::WideSecond => Some(Wide::Second),
                _ => None,
            }
        }

        fn set(self, machine: &mut Machine<'_>) {
            // The monitor takes a machine for macOS's by where its firmware is.
            if matches!(self, Homes::MacOs | Homes::MacOsWithoutAvx512) {
                machine.firmware = (1 << 20, vec![0; 1 << 16]);
            }
            machine.without_avx512 = self == Homes::MacOsWithoutAvx512;
            if let Some(wide) = self.wide() {
                machine.wide = wide;
            }
        }
    }

    /// Whether the monitor compares what vCPUs may enter with ARM's tables: `cargo xtask vm --checks`.
    fn has_checks() -> bool {
        std::env::var("ROOTSTOCK_CHECKS").is_ok_and(|its| !its.is_empty())
    }

    /// What else a part's programs have as users have it, by the part's number alone: a run that fails does so again with the same.
    #[derive(Clone, Copy, Debug)]
    struct Rest {
        /// A CPU without PCID and without SHA, as the older ones of PCs are, and one whose timer only counts down, as Windows has it on AMD's.
        is_old: bool,
        /// A host whose KVM can't throw a vCPU out for another one, as before Linux 5.17: each answer to a TLBI is waited for.
        is_host_old: bool,
        /// A translation file, and no vCPU of the monitor's own, so that the others do its work.
        is_kept: bool,
    }

    impl Rest {
        fn of(part: usize) -> Rest {
            Rest {
                is_old: has_other_machines() && part.is_multiple_of(4),
                // With the checks the others are thrown out at once, so all parts are to have that there.
                is_host_old: has_other_machines() && !has_checks() && part % 4 == 3,
                // The parts that have none here have one with the checks.
                is_kept: (part / 2 + usize::from(has_checks())).is_multiple_of(2),
            }
        }

        fn set(self, machine: &mut Machine<'_>, path: &Path) {
            (machine.without_sha, machine.without_pcid) = (self.is_old, self.is_old);
            machine.without_deadline = self.is_old;
            machine.without_hyperv = self.is_host_old;
            if self.is_kept {
                machine.own_cpu = false;
                machine.store = Some(path.to_path_buf());
            }
        }
    }

    /// The programs that take longest, in parts. A test runs one part, and the last one all other programs, or a whole run waits for
    /// a single test at its end.
    const LONGEST: [&[&str]; 17] = [
        &["order"],
        &["order-first"],
        &["order-last"],
        &["order-all"],
        &["order-el0"],
        &["order-el0-first"],
        &["order-el0-last"],
        &["order-el0-all"],
        &["recode"],
        &["wakes"],
        &["straddle-16k", "remap"],
        &["straddle-4k", "pointers"],
        &["regions"],
        &["endings"],
        &["exclusives", "handoff", "allocator"],
        &["again", "hot", "interrupts-smp"],
        &["kicked"],
    ];

    /// The programs of a part, from 1 on, with their places in the list; of `BARE_ONLY` alone, if that is set.
    fn part(part: usize) -> impl Iterator<Item = (usize, &'static Program)> {
        let only = std::env::var("BARE_ONLY").ok();
        PROGRAMS.iter().enumerate().filter(move |(_, program)| {
            let its = LONGEST
                .iter()
                .position(|names| names.contains(&program.name))
                .unwrap_or(LONGEST.len());
            its + 1 == part && only.as_ref().is_none_or(|only| only == program.name)
        })
    }

    macro_rules! in_parts {
        ($needs:literal $these:ident: $($name:ident $part:literal)*) => {$(
            #[test]
            #[ignore = $needs]
            fn $name() {
                $these($part);
            }
        )*};
    }

    /// All that a user's machine has and the other programs' have not, at once: the firmware's memory where macOS has it, and with that its plan
    /// of registers, a translation file, first empty and then full, and no vCPU of the monitor's own. `cargo xtask vm` runs this on the
    /// very file that users get as well.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn a_program_has_all_that_macos_has() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE");
        let path = new_path("as-macos");
        let is_it = |(_, program): &(usize, &Program)| program.name == "interrupts-smp";
        let (number, program) = PROGRAMS.iter().enumerate().find(is_it).unwrap();
        for start in 1..=2 {
            let set = |machine: &mut Machine<'_>| {
                if has_other_machines() {
                    machine.firmware = (1 << 20, vec![0; 1 << 16]);
                }
                machine.store = Some(path.clone());
                machine.store_len = 1 << 30;
                machine.own_cpu = false;
            };
            let (wrong, log) = run_told(&monitor, &programs, number, program, set, |_, _| ());
            assert_eq!(wrong, None, "start {start}");
            let is_macos = ["register plan 7", "register plan 8"].map(|plan| log.contains(plan));
            assert!(is_macos.contains(&true) || !has_other_machines(), "{log}");
        }
        std::fs::remove_file(path).unwrap();
    }

    fn as_on_a_real_chip(which: usize) {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let [programs, with_48_bits] = ["ROOTSTOCK_BARE", "ROOTSTOCK_BARE_WIDE"].map(file);
        let effort = number("BARE_EFFORT", 1);
        let (rest, path) = (Rest::of(which), new_path("part"));
        println!("part {which}: {rest:?}");
        let harder = |machine: &mut Machine<'_>, registers: Homes| {
            machine.arm_x0 |= u64::from(effort) << 32;
            machine.limit *= effort;
            registers.set(machine);
            rest.set(machine, &path);
        };
        let mut failed = Vec::new();
        let each = |(number, program)| {
            (Homes::to_try(which).iter()).map(move |&registers| (number, program, registers))
        };
        for (number, program, registers) in part(which).flat_map(each) {
            let name = program.name;
            let set = |machine: &mut Machine<'_>| harder(machine, registers);
            let programs = if registers.wide().is_some() {
                &with_48_bits
            } else {
                &programs
            };
            match (
                run(&monitor, programs, number, program, set),
                NOT_YET.contains(&name),
            ) {
                (None, false) => (),
                (None, true) => println!("{name} is right now: take it off the list"),
                (Some(why), true) => println!("{name}, not yet:\n{why}"),
                (Some(why), false) => {
                    println!(
                        "{name} FAILED with the registers of {registers:?} and {rest:?}:\n{why}"
                    );
                    failed.push(name);
                }
            }
        }
        // `hot` is there for better code. It runs by the clock, and on a host with much else to do little of that is made in a run.
        let hot = part(which).find(|(_, program)| program.name == "hot");
        let least = if hot.is_some() { 20 } else { 0 };
        for (number, program) in hot.into_iter().cycle().take(5) {
            if is_enough(least) || !failed.is_empty() {
                break;
            }
            let set = |machine: &mut Machine<'_>| harder(machine, Homes::to_try(which)[0]);
            if let Some(why) = run(&monitor, &programs, number, program, set) {
                println!("hot FAILED:\n{why}");
                failed.push("hot");
            }
        }
        // There is none where nothing ran, by `BARE_ONLY`.
        let _ = std::fs::remove_file(path);
        assert!(failed.is_empty(), "{failed:?}");
        ran_in_regions(least);
    }

    in_parts! { "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too" as_on_a_real_chip:
        bare_programs_see_what_they_see_on_a_real_chip_1_of_18 1
        bare_programs_see_what_they_see_on_a_real_chip_2_of_18 2
        bare_programs_see_what_they_see_on_a_real_chip_3_of_18 3
        bare_programs_see_what_they_see_on_a_real_chip_4_of_18 4
        bare_programs_see_what_they_see_on_a_real_chip_5_of_18 5
        bare_programs_see_what_they_see_on_a_real_chip_6_of_18 6
        bare_programs_see_what_they_see_on_a_real_chip_7_of_18 7
        bare_programs_see_what_they_see_on_a_real_chip_8_of_18 8
        bare_programs_see_what_they_see_on_a_real_chip_9_of_18 9
        bare_programs_see_what_they_see_on_a_real_chip_10_of_18 10
        bare_programs_see_what_they_see_on_a_real_chip_11_of_18 11
        bare_programs_see_what_they_see_on_a_real_chip_12_of_18 12
        bare_programs_see_what_they_see_on_a_real_chip_13_of_18 13
        bare_programs_see_what_they_see_on_a_real_chip_14_of_18 14
        bare_programs_see_what_they_see_on_a_real_chip_15_of_18 15
        bare_programs_see_what_they_see_on_a_real_chip_16_of_18 16
        bare_programs_see_what_they_see_on_a_real_chip_17_of_18 17
        bare_programs_see_what_they_see_on_a_real_chip_18_of_18 18
    }

    /// `which`: a bit that the monitor's `plant.rs` has, and what the checks say then.
    fn late(which: usize) {
        // Without them nothing is late, and the program takes the bit for hours that it is to rest.
        if std::env::var("ROOTSTOCK_CHECKS").is_ok_and(|its| its.is_empty()) {
            println!("only for `cargo xtask vm --checks`");
            return;
        }
        let (bit, told) = [
            (61, "stays, whose words were others before the ic for All"),
            (62, "stays, where the tables have"),
            (63, "stays, whose words were others before the ic for Page"),
        ][which];
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE");
        let recode = |program: &Program| program.name == "recode";
        let number = PROGRAMS.iter().position(recode).unwrap();
        let mut machine = of_program(&monitor, &programs, number, &PROGRAMS[number]);
        machine.arm_x0 |= 1 << bit;
        machine.limit = Duration::from_secs(60);
        let outcome = machine.run().unwrap();
        let late = outcome
            .log
            .lines()
            .filter(|line| line.contains("one was late"));
        let (missed, noticed): (Vec<_>, Vec<_>) =
            late.partition(|line| line.contains(", 0 times noticed"));
        println!(
            "bit {bit}: {:?}, {:?}, {} late ones noticed and {} not",
            outcome.end,
            outcome.took,
            noticed.len(),
            missed.len()
        );
        let lines = outcome.log.lines();
        let (right, others): (Vec<_>, Vec<_>) = lines
            .filter(|line| line.contains("checks: WRONG"))
            .partition(|line| line.contains(told));
        if outcome.end != End::Off || right.is_empty() || !others.is_empty() {
            println!("{}\n{}\n{}", outcome.console, outcome.log, outcome.cpus);
            panic!(
                "alarms by its rule and by others: {}, {}",
                right.len(),
                others.len()
            );
        }
    }

    in_parts! { "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too" late:
        the_checks_tell_of_an_ic_for_all_that_is_worked_off_late 0
        the_checks_tell_of_a_tlbi_that_is_worked_off_late 1
        the_checks_tell_of_an_ic_for_a_page_that_is_worked_off_late 2
    }

    /// The kernel comes to more x86 page tables than a vCPU has, or to a new one each time that it uses the same block, and a program that
    /// was forgotten needs some again. A monitor stood there with interrupts off for good, after 30 ms here and after half an hour of macOS.
    fn finds_page_tables(which: usize) {
        let name = ["blocks", "one-block"][which];
        let number = CASES.iter().position(|of| of.name == name).unwrap();
        let mut machine = Machine::new(flat(&file("ROOTSTOCK_MONITOR")).unwrap());
        machine.ram = Span {
            at: RAM,
            len: RAM_LEN,
        };
        machine.load.push((LOAD, file("ROOTSTOCK_BARE")));
        machine.arm_entry = LOAD;
        machine.arm_x0 = (PROGRAMS.len() + number) as u64;
        // It takes less than half a second.
        machine.limit = Duration::from_secs(10);
        let outcome = machine.run().unwrap();
        println!("{:?}, {}", outcome.took, outcome.console);
        let (log, cpus) = (&outcome.log, &outcome.cpus);
        assert_eq!(outcome.end, End::Off, "{log}\n{cpus}");
    }

    in_parts! { "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too" finds_page_tables:
        a_program_finds_page_tables_beside_more_blocks_than_there_are 0
        a_program_finds_page_tables_beside_a_block_that_comes_and_goes 1
    }

    /// The monitor is in the same 48 bits of address as the two halves of the guest, and each access asks whether its address is there. One that
    /// did not would read what the monitor has, or change it. A machine whose kernel is where programs begin goes on in the second layout, once.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: it has no wide machine"]
    fn a_wide_machine_gives_what_is_mapped_where_the_monitor_is() {
        for (wide, widened, moved) in [
            (Wide::WhenAsked, 1, 1),
            (Wide::Always, 0, 1),
            (Wide::Second, 0, 0),
        ] {
            let log = all_parts(wide);
            let count = |what| log.matches(what).count();
            assert_eq!((count(WIDENED), count(MOVED)), (widened, moved), "{log}");
        }
    }

    fn all_parts(wide: Wide) -> String {
        let number = CASES.iter().position(|of| of.name == "parts").unwrap();
        let mut machine = Machine::new(flat(&file("ROOTSTOCK_MONITOR")).unwrap());
        machine.wide = wide;
        machine.heap = heap();
        machine.ram = Span {
            at: RAM,
            len: RAM_LEN,
        };
        machine.load.push((LOAD, file("ROOTSTOCK_BARE_WIDE")));
        machine.arm_entry = LOAD;
        machine.arm_x0 = (PROGRAMS.len() + number) as u64;
        let outcome = machine.run().unwrap();
        println!("{}{:?}", outcome.console, outcome.took);
        let told = outcome
            .console
            .lines()
            .filter(|line| line.contains("wrong"));
        let is_right = |line: &str| line.contains(": 0 ");
        assert_eq!(outcome.end, End::Off, "{}", outcome.log);
        assert_eq!(told.clone().count(), 5);
        assert!(told.into_iter().all(is_right));
        assert!(self::is_right(&outcome), "{}", outcome.log);
        // By hand each takes some microseconds, as in the second layout.
        let one = outcome
            .console
            .lines()
            .find_map(|line| line.strip_prefix("a store there: ")?.strip_suffix(" ps"))
            .unwrap();
        let ps: u64 = one.parse().unwrap();
        assert!(ps < 200_000 || matches!(wide, Wide::Second), "{ps} ps");
        outcome.log
    }

    /// A machine that is saved and goes on, as a wide one in each layout. A saved one says nothing of that, and so it is asked for again.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: it has no wide machine"]
    fn a_wide_machine_is_suspended_in_either_layout_and_goes_on() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE_WIDE");
        let mut state = seed();
        for (name, wide) in ["paging-4k", "code"]
            .into_iter()
            .flat_map(|name| [Wide::WhenAsked, Wide::Always, Wide::Second].map(|wide| (name, wide)))
        {
            let number = PROGRAMS.iter().position(|of| of.name == name).unwrap();
            let program = &PROGRAMS[number];
            let machine = || {
                let mut machine = of_program(&monitor, &programs, number, program);
                machine.wide = wide;
                machine
            };
            let ran = machine().run().unwrap().ran;
            let (outcome, hops) = hop(machine, ran, &mut state, |_| ());
            println!("{name} as {wide:?} ran {ran:?}; suspended {hops} times");
            assert_eq!(
                judge::judge(program, &outcome, true),
                None,
                "{name}, {wide:?}"
            );
        }
    }

    /// Nobody tells the machine what its kernel will ask for. Once it does, a new monitor goes on behind that instruction.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: it has no wide machine"]
    fn a_machine_goes_on_as_a_wide_one_when_its_kernel_asks_for_48_bits() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE_WIDE");
        for name in ["paging-4k", "code", "wide"] {
            let number = PROGRAMS.iter().position(|of| of.name == name).unwrap();
            let program = &PROGRAMS[number];
            let (wrong, log) = run_told(&monitor, &programs, number, program, |_| (), |_, _| ());
            assert_eq!(wrong, None, "{name}");
            assert_eq!(log.matches(WIDENED).count(), 1, "{log}");
            assert_eq!(log.matches("goes on from a state").count(), 1, "{log}");
        }
    }

    /// xorshift64.
    fn random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// Whether a monitor that looks, by `cargo xtask vm --checks`, has found nothing wrong. A guest may go on all the same where one has, and
    /// what a test that passes has said is shown nowhere but with `--success-output=immediate`: then this says how much was compared.
    fn is_right(outcome: &Outcome) -> bool {
        judge::note_forgotten(&outcome.log);
        // Four from `lay` on are parts of units that nobody could compare. Those of an earlier start may lie elsewhere, as an idle vCPU makes units
        // anew by which ways branches went, and that nobody knows any more: where other kernels have filled the file, that can be a
        // quarter of all. A fault that moves instructions isn't seen in these.
        const WHAT: [&str; 11] = [
            "pages,",
            "returns,",
            "spaces",
            "units,",
            "parts",
            "lay",
            "may",
            "might",
            "could",
            "entries",
            "unchecked,",
        ];
        let mut compared = BTreeMap::new();
        for line in outcome.log.lines() {
            // Each vCPU says it now and then, for all that it did so far. So it was that much, and up to twice as much.
            let Some((_, line)) = line.split_once("checks: cpu ") else {
                continue;
            };
            let words: Vec<&str> = line.split_whitespace().collect();
            let count = |what| {
                let two = words.windows(2).find(|two| two[1] == what);
                two.and_then(|two| two[0].parse::<u64>().ok()).unwrap_or(0)
            };
            compared.insert(words[0], WHAT.map(count));
        }
        if !compared.is_empty() {
            let [
                pages,
                returns,
                spaces,
                units,
                parts,
                elsewhere,
                said,
                unknown,
                forgotten,
                entries,
                unchecked,
            ] = core::array::from_fn(|n| compared.values().map(|all| all[n]).sum::<u64>());
            println!(
                "compared at least {pages} pages, {returns} returns, {spaces} spaces, {units} units; {parts} parts of units made again; not compared of these: {elsewhere} lay elsewhere, {said} by what memory says now, {unknown} by what an earlier start knew, {forgotten} by what this one has forgotten; {unchecked} of {entries} entries went without, as the check before had taken long"
            );
            // Up to 85 of 26,231 on 28 December 2026, and 2,165 of 13,231 with another byte in each unit from the file.
            if unknown > 50 && 20 * unknown > parts {
                println!(
                    "{unknown} of {parts} parts have other code than this translator makes, at the same places: does it still give the same for the same words, and does the file give back what was put in it? Their first bytes: the lines `is not compared from byte`"
                );
                return false;
            }
        }
        let is_wrong = |line: &str| line.contains("checks: WRONG");
        !outcome.log.lines().any(is_wrong)
    }

    /// Runs what `machine` makes to its end, but suspends it `HOPS` times on the way, and has it go on in another monitor each time, with twice the memory and with as much as at first in turn. `ran` is how
    /// long it ran without that: the moments are spread over it, at random. Gives how often it was, which may be more or less. `look` sees each state.
    /// `ROOTSTOCK_BEFORE` names an older monitor that it begins in. What is printed says which one the guest was in for each of its lines.
    fn hop(
        machine: impl Fn() -> Machine<'static>,
        ran: Duration,
        state: &mut u64,
        look: impl Fn(&Saved),
    ) -> (Outcome, u32) {
        let most = number("HOPS", 6);
        let twice = 2 * ran.as_nanos() as u64 / u64::from(most.max(1));
        let mut older = std::env::var_os("ROOTSTOCK_BEFORE")
            .map(|path| flat(&std::fs::read(path).unwrap()).unwrap());
        let mut lines = 0;
        let mut from: Option<Saved> = None;
        for hops in 0.. {
            let mut machine = machine();
            machine.from = from.take();
            let by = if older.is_some() {
                "the older one"
            } else {
                "this one"
            };
            machine.monitor = older.take().unwrap_or(machine.monitor);
            // No state says how much memory its monitor had, as the next may be on a host with more of it or less.
            if hops % 2 == 1 {
                machine.heap *= 2;
                machine.cache *= 2;
            }
            let after = random(state) % twice.max(1);
            // It ends some day: a new monitor translates all code again, and may do little else in so short a time.
            machine.suspend = (hops < 2 * most).then_some(Duration::from_nanos(after));
            let run = machine.run();
            let mut outcome = run.unwrap_or_else(|why| {
                panic!("start {hops}, to be suspended after {after} ns: {why}")
            });
            let said = outcome.console.lines().count();
            println!(
                "start {hops}, in {by}: lines {lines} to {said}, {:?}",
                outcome.end
            );
            lines = said;
            if outcome.end != End::Suspended {
                return (outcome, hops);
            }
            assert!(is_right(&outcome), "{}", outcome.log);
            from = outcome.saved.take();
            from.iter().for_each(&look);
        }
        unreachable!()
    }

    /// `HOPS_SEED` is at which moments.
    fn seed() -> u64 {
        u64::from(number("HOPS_SEED", 1)) << 32 | 0x9e37_79b9
    }

    fn suspended(which: usize) {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE");
        let mut state = seed();
        let mut failed = Vec::new();
        for (number, program) in part(which) {
            let name = program.name;
            if NOT_YET.contains(&name) {
                continue;
            }
            let machine = || of_program(&monitor, &programs, number, program);
            let whole = machine().run().unwrap();
            let ran = whole.ran;
            // What is wrong without a suspend as well has nothing to do with one.
            if let Some(why) = judge(program, &whole) {
                println!(
                    "{name} FAILED, not suspended:\n{why}\n{}\n{}",
                    whole.console, whole.log
                );
                failed.push(name);
                continue;
            }
            let begun = Instant::now();
            let (outcome, hops) = hop(machine, ran, &mut state, |_| ());
            println!(
                "{name} ran {ran:?}; suspended {hops} times it took {:?}",
                begun.elapsed()
            );
            if let Some(why) = judge(program, &outcome) {
                // Which call went wrong and how is behind the first line that differs, and it seldom does so twice.
                println!(
                    "{name} FAILED:\n{why}\n{}\n{}",
                    outcome.console, outcome.log
                );
                failed.push(name);
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    in_parts! { "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too" suspended:
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_1_of_18 1
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_2_of_18 2
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_3_of_18 3
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_4_of_18 4
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_5_of_18 5
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_6_of_18 6
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_7_of_18 7
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_8_of_18 8
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_9_of_18 9
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_10_of_18 10
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_11_of_18 11
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_12_of_18 12
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_13_of_18 13
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_14_of_18 14
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_15_of_18 15
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_16_of_18 16
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_17_of_18 17
        a_program_that_is_suspended_goes_on_in_another_monitor_as_if_nothing_had_been_18_of_18 18
    }

    /// A `dsb` waits for every vCPU that may still be in dropped code. One that stopped as if it were would never answer, and the one at the
    /// `dsb` never come to its own stop. Mostly KVM's mark for a vCPU without a CPU ends such a wait: not here.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: it uses all that the host's KVM has"]
    fn a_vcpu_that_waits_for_one_that_has_stopped_gets_on_and_stops_too_in_remap() {
        stops("remap");
    }

    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: it uses all that the host's KVM has"]
    fn a_vcpu_that_waits_for_one_that_has_stopped_gets_on_and_stops_too_in_regions() {
        stops("regions");
    }

    fn stops(name: &str) {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE");
        let mut state = seed();
        for (number, program) in (0..).zip(PROGRAMS) {
            if program.name != name {
                continue;
            }
            let machine = || {
                let mut machine = of_program(&monitor, &programs, number, program);
                machine.without_steal_time = true;
                machine.without_hyperv = true;
                machine
            };
            let whole = machine().run().unwrap();
            assert_eq!(judge(program, &whole), None);
            let (outcome, hops) = hop(machine, whole.ran, &mut state, |_| ());
            println!(
                "{} ran {:?}; suspended {hops} times",
                program.name, whole.ran
            );
            assert_eq!(judge(program, &outcome), None);
        }
    }

    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: its state isn't the monitor's alone"]
    fn a_suspended_machine_goes_on_from_its_state_twice_and_no_other_machine_does() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE");
        let (number, program) = (0..)
            .zip(PROGRAMS)
            .find(|(_, program)| program.name == "exclusives")
            .unwrap();
        let machine = || of_program(&monitor, &programs, number, program);
        let mut first = machine();
        first.suspend = Some(Duration::ZERO);
        let saved = first.run().unwrap().saved.expect("it was over at once");
        for _ in 0..2 {
            let mut machine = machine();
            machine.from = Some(saved.copy().unwrap());
            let outcome = machine.run().unwrap();
            assert_eq!(judge(program, &outcome), None);
        }
        let refused = |saved: Saved, cpus: u32| {
            let mut machine = machine();
            machine.cpus = cpus;
            machine.from = Some(saved);
            let outcome = machine.run().unwrap();
            assert_eq!(outcome.end, End::NoState, "{}", outcome.log);
            outcome.log
        };
        let log = refused(saved.copy().unwrap(), program.cpus + 1);
        assert!(log.contains("the number of vCPUs was"), "{log}");
        let mut wrong = saved.copy().unwrap();
        let middle = wrong.state.len() / 2;
        wrong.state[middle] ^= 4;
        let log = refused(wrong, program.cpus);
        assert!(log.contains("not as it was written"), "{log}");
        let mut short = saved;
        short.state.truncate(middle);
        let log = refused(short, program.cpus);
        assert!(log.contains("no state of a machine"), "{log}");
    }

    /// What no start would take is refused by the look before it, for the same reason, and a look changes nothing: the machine goes on from the same
    /// state behind it, and the translation file isn't touched. One on another CPU is told of no difference.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: it looks by itself"]
    fn a_look_at_a_suspended_machine_tells_whether_it_could_go_on() {
        type Change<'a> = &'a dyn Fn(&mut Machine<'_>);
        fn state<'a>(machine: &'a mut Machine<'_>) -> &'a mut Vec<u8> {
            &mut machine.from.as_mut().unwrap().state
        }
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE");
        let own_cpus = std::mem::offset_of!(abi::ImageHeader, own_cpus);
        let own_cpus = monitor[own_cpus..][..4].try_into().unwrap();
        assert!(u32::from_le_bytes(own_cpus) & abi::LOOKS != 0);
        let (number, program) = (0..)
            .zip(PROGRAMS)
            .find(|(_, program)| program.name == "exclusives")
            .unwrap();
        let machine = || {
            let mut machine = of_program(&monitor, &programs, number, program);
            machine.engine.at = 0x1200_0000;
            machine
        };
        let mut first = machine();
        first.suspend = Some(Duration::ZERO);
        let saved = first.run().unwrap().saved.expect("it was over at once");
        let path = std::env::temp_dir().join(format!("look-{}", std::process::id()));
        let look = |change: Change<'_>| {
            let mut machine = machine();
            machine.looks_only = true;
            machine.from = Some(saved.copy().unwrap());
            machine.store = Some(path.clone());
            change(&mut machine);
            let outcome = machine.run().unwrap();
            assert!(!path.exists(), "it has made the translation file");
            assert!(!outcome.log.contains("goes on"), "{}", outcome.log);
            (outcome.end, outcome.log)
        };
        let fits: [Change<'_>; 3] = [&|_| (), &|machine| machine.own_cpu = false, &|machine| {
            machine.without_sha = true
        }];
        for change in fits {
            let (end, log) = look(change);
            assert_eq!(end, End::Fits, "{log}");
        }
        let middle = saved.state.len() / 2;
        let reasons: [(&str, Change<'_>); 5] = [
            ("the number of vCPUs was", &|machine| machine.cpus += 1),
            ("the address of the AES engine was 0x12000000", &|machine| {
                machine.engine.at += 0x1_0000;
            }),
            ("it has form", &|machine| state(machine)[8] ^= 0x80),
            ("not as it was written", &|machine| {
                state(machine)[middle] ^= 4;
            }),
            ("no state of a machine", &|machine| {
                state(machine).truncate(middle);
            }),
        ];
        for (reason, change) in reasons {
            let (end, log) = look(change);
            assert_eq!(end, End::NoState, "{log}");
            let last = log.trim_end().lines().last().unwrap();
            assert!(last.contains(reason), "{last}");
        }
        let mut machine = machine();
        machine.from = Some(saved);
        assert_eq!(judge(program, &machine.run().unwrap()), None);
    }

    /// Runs a program given by its words as in [`runs_to_its_end`], which is suspended where `is_there` finds its vCPU, and has to switch the
    /// machine off once it goes on. `is_there` has the program's address as well.
    fn goes_on_to_its_end(parts: &[(u64, &[u32])], is_there: impl Fn(&Registers, u64) -> bool) {
        goes_on(parts, &|machine| machine, |vcpus, entry| {
            is_there(&vcpus[0], entry)
        });
    }

    /// The same for a machine with more to it, which `with` gives it.
    fn goes_on(
        parts: &[(u64, &[u32])],
        with: &dyn Fn(Machine<'static>) -> Machine<'static>,
        is_there: impl Fn(&[Registers], u64) -> bool,
    ) {
        const TRIES: u32 = 20;
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let machine = || {
            let mut machine = with(Machine::new(monitor.clone()));
            // None needs more than half a second of its own.
            machine.limit = Duration::from_secs(20);
            machine.arm_entry = machine.ram.at + 0x8000;
            for &(at, words) in parts {
                let bytes = words.iter().flat_map(|word| word.to_le_bytes()).collect();
                machine.load.push((machine.arm_entry + at, bytes));
            }
            machine
        };
        let first = || {
            let machine = machine();
            let entry = machine.arm_entry;
            let first = machine.suspend_where(|vcpus| is_there(vcpus, entry));
            first.run().unwrap()
        };
        // Where the host looks too late, the program is past that place and has ended.
        let mut tries = (0..TRIES).map(|_| first());
        let first = tries.find(|first| first.end != End::Off);
        let first = first.expect("it was never found there");
        assert_eq!(first.end, End::Suspended, "{}\n{}", first.log, first.cpus);
        let mut second = machine();
        second.from = first.saved;
        let second = second.run().unwrap();
        assert_eq!(second.end, End::Off, "{}\n{}", second.log, second.cpus);
    }

    /// What a new monitor needs until it is ready is no time that the guest sees: a program that waits for a word of another vCPU's would find
    /// it seconds late on a slow host, and give up. Here the counter's reading is what each state was taken at.
    /// The monitor with checks takes longest, 5 ms more than the others: `cargo xtask vm --checks` is what would show it.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it doesn't say since when the monitor is ready"]
    fn a_suspended_machine_sees_nothing_of_the_time_that_the_next_monitor_needs_to_start() {
        const TICKS: f64 = 24e6;
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let machine = |from| {
            let mut machine = Machine::new(monitor.clone());
            machine.arm_entry = machine.ram.at + 0x8000;
            let forever = 0x1400_0000_u32; // b .
            machine
                .load
                .push((machine.arm_entry, forever.to_le_bytes().to_vec()));
            machine.suspend = Some(Duration::from_millis(20));
            machine.from = from;
            machine.run().unwrap()
        };
        let counter = |outcome: &Outcome| {
            let (_, at) = outcome.log.split_once("from a state, at 0x").unwrap();
            let digits = at.split(' ').next().unwrap();
            u64::from_str_radix(digits, 16).unwrap()
        };
        let mut before = machine(machine(None).saved);
        let mut least = f64::MAX;
        // One may lose its CPU between the counter's start and the word that it is ready, but not each.
        for _ in 0..10 {
            let next = machine(before.saved.take());
            let seen = (counter(&next) - counter(&before)) as f64 / TICKS;
            println!(
                "the guest saw {seen:.4} s, and the monitor was ready for {:?}",
                before.ran
            );
            least = least.min(seen - before.ran.as_secs_f64());
            before = next;
        }
        assert!(least < 0.001, "{least} s more");
    }

    /// Nothing wakes this one. In the machine that goes on it starts anew, as PSCI lets it at any time, and not behind its call. Before that call
    /// is made there is nothing to go on from: the next machine would make it, and sleep for good.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it shows no registers"]
    fn a_suspended_machine_that_slept_by_system_suspend_starts_at_its_orders() {
        let program = [
            0xd2b8_8000_u32, // mov x0, #0xc4000000
            0x9100_3800,     // add x0, x0, #14: SYSTEM_SUSPEND
            0x1000_00c1,     // adr x1, 2f
            0xd282_4682,     // mov x2, #0x1234
            0xd400_0002,     // hvc #0
            0xd2b0_8000,     // 1: mov x0, #0x84000000
            0x9100_2400,     // add x0, x0, #9: SYSTEM_RESET
            0xd400_0002,     // hvc #0
            0xd282_4681,     // 2: mov x1, #0x1234
            0xeb01_001f,     // cmp x0, x1
            0x54ff_ff61,     // b.ne 1b
            0xd2b0_8000,     // mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8: SYSTEM_OFF
            0xd400_0002,     // hvc #0
        ];
        goes_on_to_its_end(&[(0, &program)], |vcpu, _| vcpu.on == 0);
    }

    /// A vCPU that is kicked before it waits doesn't wait. With the kick lost it would sleep for good.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it shows no registers"]
    fn a_kick_from_before_the_machine_was_suspended_ends_a_wait_behind_that() {
        let program = [
            0xd2b8_6000_u32, // mov x0, #0xc3000000
            0x9100_1800,     // add x0, x0, #6: a kick
            0xd280_0001,     // mov x1, #0: for itself
            0xd400_0002,     // hvc #0
            0xd53b_e042,     // mrs x2, cntvct_el0
            0xd2a0_0483,     // mov x3, #0x240000: 98 ms
            0x8b03_0042,     // add x2, x2, x3
            0xd53b_e043,     // 1: mrs x3, cntvct_el0
            0xeb02_007f,     // cmp x3, x2
            0x54ff_ffc3,     // b.lo 1b
            0xd2b8_6000,     // mov x0, #0xc3000000
            0x9100_1400,     // add x0, x0, #5: waits for a kick
            0xd400_0002,     // hvc #0
            0xd2b0_8000,     // mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8: SYSTEM_OFF
            0xd400_0002,     // hvc #0
        ];
        // Behind the kick, and before the wait.
        goes_on_to_its_end(&[(0, &program)], |vcpu, entry| {
            (entry + 4 * 7..entry + 4 * 10).contains(&vcpu.pc)
        });
    }

    /// Nobody kicks this vCPU, and the only one of its interrupts that could come is masked. On a host with too few CPUs, as every one is taken for in
    /// these tests, such a wait ends by itself. Its timer comes in 45 s at the earliest, or isn't on at all.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn a_wait_for_a_kick_that_never_comes_ends_by_itself() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        for is_on in [0, 1] {
            let program = [
                0xd2a8_0002_u32,          // mov x2, #0x40000000: 45 s
                0xd53b_e043,              // mrs x3, cntvct_el0
                0x8b03_0042,              // add x2, x2, x3
                0xd51b_e342,              // msr cntv_cval_el0, x2
                0xd280_0002 | is_on << 5, // mov x2, #is_on
                0xd51b_e322,              // msr cntv_ctl_el0, x2
                0xd2b8_6000,              // mov x0, #0xc3000000
                0x9100_1400,              // add x0, x0, #5: waits for a kick
                0xd400_0002,              // hvc #0
                0xd2b0_8000,              // mov x0, #0x84000000
                0x9100_2000,              // add x0, x0, #8: SYSTEM_OFF
                0xd400_0002,              // hvc #0
            ];
            let mut machine = Machine::new(monitor.clone());
            machine.limit = Duration::from_secs(10);
            // QEMU has the device tree in the first MiB.
            machine.arm_entry = machine.ram.at + (2 << 20);
            let bytes = program.iter().flat_map(|word| word.to_le_bytes());
            machine.load.push((machine.arm_entry, bytes.collect()));
            let outcome = machine.run().unwrap();
            let Outcome { end, log, cpus, .. } = outcome;
            assert_eq!(
                end,
                End::Off,
                "the timer's control is {is_on}: {log}\n{cpus}"
            );
        }
    }

    /// It read whose CPU it has before it was suspended, and chose its ways by that. The machine that goes on names another one, as a newer VMM does.
    /// `ROOTSTOCK_BEFORE` names an older monitor that it begins in.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: its `virt` names no other CPU"]
    fn a_suspended_machine_keeps_the_cpu_that_it_was_shown() {
        let program = [
            0xd538_0001_u32, // mrs x1, midr_el1
            0xd53b_e042,     // mrs x2, cntvct_el0
            0xd2a0_0483,     // mov x3, #0x240000: 98 ms
            0x8b03_0042,     // add x2, x2, x3
            0xd53b_e043,     // 1: mrs x3, cntvct_el0
            0xeb02_007f,     // cmp x3, x2
            0x54ff_ffc3,     // b.lo 1b
            0xd538_0004,     // mrs x4, midr_el1
            0xcb01_0084,     // sub x4, x4, x1
            0xb500_0004,     // cbnz x4, . : for ever if it is another
            0xd2b0_8000,     // mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8: SYSTEM_OFF
            0xd400_0002,     // hvc #0
        ];
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let older = std::env::var_os("ROOTSTOCK_BEFORE")
            .map(|path| flat(&std::fs::read(path).unwrap()).unwrap());
        for [named, then] in [[0, 0x610f_0000], [0x610f_0000, 0]] {
            let machine = |midr| {
                let mut machine = Machine::new(monitor.clone());
                machine.midr = midr;
                machine.limit = Duration::from_secs(20);
                machine.arm_entry = machine.ram.at + 0x8000;
                let bytes = program.iter().flat_map(|word| word.to_le_bytes()).collect();
                machine.load.push((machine.arm_entry, bytes));
                machine
            };
            let is_there = |vcpus: &[Registers], entry: u64| {
                (entry + 4 * 4..entry + 4 * 7).contains(&vcpus[0].pc)
            };
            // Where the host looks too late, the program has ended.
            let mut tries = (0..20).map(|_| {
                let mut machine = machine(named);
                machine.monitor = older.clone().unwrap_or(machine.monitor);
                let entry = machine.arm_entry;
                let machine = machine.suspend_where(|vcpus| is_there(vcpus, entry));
                machine.run().unwrap()
            });
            let first = tries.find(|first| first.end != End::Off);
            let first = first.expect("it was never found there");
            assert_eq!(first.end, End::Suspended, "{}\n{}", first.log, first.cpus);
            let mut second = machine(then);
            second.from = first.saved;
            let second = second.run().unwrap();
            assert_eq!(second.end, End::Off, "{}\n{}", second.log, second.cpus);
        }
    }

    /// What it stored 32 GiB on is there for the next monitor, which has a table of all pages to make for that size too.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it shows no registers"]
    fn a_machine_with_more_than_32_gib_is_suspended_and_goes_on() {
        let program = [
            0x1000_0001_u32, // adr x1, .
            0xd2c0_0102,     // mov x2, #0x800000000: 32 GiB
            0x8b02_0021,     // add x1, x1, x2
            0xd282_4684,     // mov x4, #0x1234
            0xf900_0024,     // str x4, [x1]
            0xd53b_e042,     // mrs x2, cntvct_el0
            0xd2a0_0483,     // mov x3, #0x240000: 98 ms
            0x8b03_0042,     // add x2, x2, x3
            0xd53b_e043,     // 1: mrs x3, cntvct_el0
            0xeb02_007f,     // cmp x3, x2
            0x54ff_ffc3,     // b.lo 1b
            0xf940_0023,     // ldr x3, [x1]
            0xcb04_0063,     // sub x3, x3, x4
            0xb500_0003,     // cbnz x3, . : for ever if it is another
            0xd2b0_8000,     // mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8: SYSTEM_OFF
            0xd400_0002,     // hvc #0
        ];
        let with = |mut machine: Machine<'static>| {
            of_size(&mut machine, 33);
            machine
        };
        goes_on(&[(0, &program)], &with, |vcpus, entry| {
            (entry + 4 * 8..entry + 4 * 11).contains(&vcpus[0].pc)
        });
    }

    /// The vCPU remembers where an interrupt stopped it in the middle of a unit, with where the registers were there. The machine that goes on
    /// has only what ARM knows of that, and nothing of this: the handler, in which it was suspended, goes back by the registers all the same.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it shows no registers"]
    fn a_machine_suspended_in_an_interrupt_goes_back_to_the_middle_of_what_that_stopped() {
        let program = [
            0x1000_4001_u32, // adr x1, #0x800
            0xd518_c001,     // msr vbar_el1, x1
            0xd2a1_0002,     // mov x2, #0x8000000: the distributor
            0x5280_0243,     // mov w3, #0x12
            0xb900_0043,     // str w3, [x2]: GICD_CTLR
            0x9142_8042,     // add x2, x2, #0xa0000: the redistributor
            0xb900_145f,     // str wzr, [x2, #0x14]: GICR_WAKER
            0x9140_4042,     // add x2, x2, #0x10000
            0x1280_0003,     // mov w3, #-1
            0xb900_8043,     // str w3, [x2, #0x80]: GICR_IGROUPR0
            0x52a1_0003,     // mov w3, #0x8000000: the virtual timer
            0xb901_0043,     // str w3, [x2, #0x100]: GICR_ISENABLER0
            0xd280_1fe3,     // mov x3, #0xff
            0xd518_4603,     // msr icc_pmr_el1, x3
            0xd280_0026,     // mov x6, #0x1
            0xd518_cce6,     // msr icc_igrpen1_el1, x6
            0xd280_0004,     // mov x4, #0x0
            0xd280_0005,     // mov x5, #0x0
            0xd280_0007,     // mov x7, #0x0
            0xd288_0003,     // mov x3, #0x4000: 0.7 ms
            0xd51b_e303,     // msr cntv_tval_el0, x3
            0xd51b_e326,     // msr cntv_ctl_el0, x6
            0xd503_42ff,     // msr daifclr, #0x2
            0x9100_0484,     // 1: add x4, x4, #0x1
            0x9100_0484,     // add x4, x4, #0x1
            0xca05_0088,     // eor x8, x4, x5
            0x9100_0484,     // add x4, x4, #0x1
            0x9100_0484,     // add x4, x4, #0x1
            0x9100_0484,     // add x4, x4, #0x1
            0xca04_0108,     // eor x8, x8, x4
            0x9100_0484,     // add x4, x4, #0x1
            0x9100_0484,     // add x4, x4, #0x1
            0x9100_0484,     // add x4, x4, #0x1
            0x9100_04a5,     // add x5, x5, #0x1
            0xeb05_0c9f,     // cmp x4, x5, lsl #3
            0x5400_0041,     // b.ne 2f
            0xb4ff_fe67,     // cbz x7, 1b
            0xd2b0_8000,     // 2: mov x0, #0x84000000
            0x9a9f_07e1,     // cset x1, ne: SYSTEM_RESET for a wrong sum
            0x9100_2000,     // add x0, x0, #0x8
            0x8b01_0000,     // add x0, x0, x1
            0xd400_0002,     // hvc #0
        ];
        let interrupt = [
            0xd538_cc09_u32, // mrs x9, icc_iar1_el1
            0xd51b_e33f,     // msr cntv_ctl_el0, xzr
            0xd53b_e04a,     // mrs x10, cntvct_el0
            0xd2a0_048b,     // mov x11, #0x240000: 98 ms
            0x8b0b_014a,     // add x10, x10, x11
            0xd53b_e04b,     // 1: mrs x11, cntvct_el0
            0xeb0a_017f,     // cmp x11, x10
            0x54ff_ffc3,     // b.lo 1b
            0xd280_0027,     // mov x7, #0x1
            0xd518_cc29,     // msr icc_eoir1_el1, x9
            0xd69f_03e0,     // eret
        ];
        // In the handler's loop.
        goes_on_to_its_end(&[(0, &program), (0xa80, &interrupt)], |vcpu, entry| {
            (entry + 0xa80 + 4 * 5..entry + 0xa80 + 4 * 8).contains(&vcpu.pc)
        });
    }

    /// The VMM tells one vCPU of the devices' lines, whether it is on or off: the first. In the machine that goes on that one is off from the
    /// beginning, and the other one sleeps until something is typed, which the host does when it hears a line.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it shows no registers"]
    fn a_suspended_machine_whose_first_vcpu_was_off_hears_its_devices() {
        let program = [
            0xd2b8_8000_u32, // mov x0, #0xc4000000
            0x9100_0c00,     // add x0, x0, #3: CPU_ON
            0xd280_0021,     // mov x1, #1
            0x1000_00c2,     // adr x2, 1f
            0xaa1f_03e3,     // mov x3, xzr
            0xd400_0002,     // hvc #0
            0xd2b0_8000,     // mov x0, #0x84000000
            0x9100_0800,     // add x0, x0, #2: CPU_OFF
            0xd400_0002,     // hvc #0
            0x1000_3ee1,     // 1: adr x1, #0x800
            0xd518_c001,     // msr vbar_el1, x1
            0xd2a1_0002,     // mov x2, #0x8000000: the distributor
            0x5280_0243,     // mov w3, #0x12
            0xb900_0043,     // str w3, [x2]: GICD_CTLR
            0x5280_0043,     // mov w3, #2: the serial port's, 33
            0xb900_8443,     // str w3, [x2, #0x84]: GICD_IGROUPR1
            0xd280_0024,     // mov x4, #1
            0x9140_1845,     // add x5, x2, #0x6000
            0xf900_84a4,     // str x4, [x5, #0x108]: GICD_IROUTER33, this vCPU
            0xb901_0443,     // str w3, [x2, #0x104]: GICD_ISENABLER1
            0x9143_0042,     // add x2, x2, #0xc0000: its redistributor
            0xb900_145f,     // str wzr, [x2, #0x14]: GICR_WAKER
            0xd280_1fe3,     // mov x3, #0xff
            0xd518_4603,     // msr icc_pmr_el1, x3
            0xd518_cce4,     // msr icc_igrpen1_el1, x4
            0xd503_42ff,     // msr daifclr, #2
            0xd2a1_2006,     // mov x6, #0x9000000: the serial port
            0x5280_0203,     // mov w3, #0x10
            0xb900_38c3,     // str w3, [x6, #0x38]: tell of what is typed
            0xd53b_e047,     // mrs x7, cntvct_el0
            0xd2a0_0488,     // mov x8, #0x240000: 98 ms
            0x8b08_00e7,     // add x7, x7, x8
            0xd53b_e048,     // 2: mrs x8, cntvct_el0
            0xeb07_011f,     // cmp x8, x7
            0x54ff_ffc3,     // b.lo 2b
            0x5280_0143,     // mov w3, #0xa: a line
            0xb900_00c3,     // str w3, [x6]
            0xd503_207f,     // 3: wfi
            0x17ff_ffff,     // b 3b
        ];
        let interrupt = [
            0xd2b0_8000_u32, // mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8: SYSTEM_OFF
            0xd400_0002,     // hvc #0
        ];
        let types = |mut machine: Machine<'static>| {
            machine.cpus = 2;
            machine.listen(|_, control| control.send(b"x").unwrap())
        };
        // In the loop before the line.
        goes_on(
            &[(0, &program), (0xa80, &interrupt)],
            &types,
            |vcpus, entry| {
                let waits = entry + 4 * 32..entry + 4 * 35;
                vcpus[0].on == 0 && vcpus[1].on != 0 && waits.contains(&vcpus[1].pc)
            },
        );
    }

    /// MiB for the monitor's heap and for translated code: the 1 GiB that it has at the least, as QEMU shares it out.
    const LEAST: [u64; 2] = [512, 496];

    /// Each vCPU looks whether MPIDR_EL1 and its redistributor have the number that its machine is to give it, and wakes the next one by an SGI, the last one
    /// the first. All are started by their numbers. The guest resets the machine if something isn't so.
    fn ring(cpus: u32, guest: u32, numbers: u32, [heap, cache]: [u64; 2]) -> Outcome {
        let program = [
            0x9240_1c14_u32, // start: and x20, x0, #0xff
            0xd348_3c15,     // ubfx x21, x0, #8, #8
            0xd350_5c16,     // ubfx x22, x0, #16, #8
            0xd360_fc17,     // lsr x23, x0, #32
            0x2a00_03f8,     // mov w24, w0
            0x1000_0a7a,     // adr x26, end
            0xaa17_03e1,     // mov x1, x23
            0x9400_0041,     // bl aff
            0xd538_00a3,     // mrs x3, mpidr_el1
            0x9240_5c63,     // and x3, x3, #0xffffff
            0xeb02_007f,     // cmp x3, x2
            0x5400_0741,     // b.ne fail
            0xb500_0097,     // cbnz x23, 1f
            0xd2a1_0004,     // mov x4, #0x8000000
            0x5280_0245,     // mov w5, #0x12
            0xb900_0085,     // str w5, [x4]
            0xd2a1_0144,     // 1: mov x4, #0x80a0000
            0x8b17_4484,     // add x4, x4, x23, lsl #17
            0xb940_0c85,     // ldr w5, [x4, #12]
            0xeb02_00bf,     // cmp x5, x2
            0x5400_0621,     // b.ne fail
            0xb900_149f,     // str wzr, [x4, #0x14]
            0x9140_4084,     // add x4, x4, #0x10, lsl #12
            0x1280_0005,     // mov w5, #-1
            0xb900_8085,     // str w5, [x4, #0x80]
            0x5280_0045,     // mov w5, #2
            0xb901_0085,     // str w5, [x4, #0x100]
            0xd280_1fe5,     // mov x5, #0xff
            0xd518_4605,     // msr icc_pmr_el1, x5
            0xd280_0025,     // mov x5, #1
            0xd518_cce5,     // msr icc_igrpen1_el1, x5
            0xd503_3fdf,     // isb
            0xb837_7b45,     // str w5, [x26, x23, lsl #2]
            0xb400_0197,     // cbz x23, first
            0xd503_207f,     // 2: wfi
            0xd538_cc05,     // mrs x5, icc_iar1_el1
            0xf100_04bf,     // cmp x5, #1
            0x54ff_ffa1,     // b.ne 2b
            0xd518_cc25,     // msr icc_eoir1_el1, x5
            0x9100_06e1,     // add x1, x23, #1
            0xeb14_003f,     // cmp x1, x20
            0x9a81_03e1,     // csel x1, xzr, x1, eq
            0x9400_0023,     // bl sgi
            0xd503_207f,     // 3: wfi
            0x17ff_ffff,     // b 3b
            0xd280_0039,     // first: mov x25, #1
            0xaa19_03e1,     // 4: mov x1, x25
            0x9400_0019,     // bl aff
            0xaa02_03e1,     // mov x1, x2
            0xd2b8_8000,     // mov x0, #0xc4000000
            0x9100_0c00,     // add x0, x0, #3
            0x10ff_f9a2,     // adr x2, start
            0xaa19_8303,     // orr x3, x24, x25, lsl #32
            0xd400_0002,     // hvc #0
            0xb500_01e0,     // cbnz x0, fail
            0xb879_7b45,     // 5: ldr w5, [x26, x25, lsl #2]
            0x34ff_ffe5,     // cbz w5, 5b
            0x9100_0739,     // add x25, x25, #1
            0xeb14_033f,     // cmp x25, x20
            0x54ff_fe61,     // b.ne 4b
            0xd280_0021,     // mov x1, #1
            0x9400_0010,     // bl sgi
            0xd503_207f,     // 6: wfi
            0xd538_cc05,     // mrs x5, icc_iar1_el1
            0xf100_04bf,     // cmp x5, #1
            0x54ff_ffa1,     // b.ne 6b
            0xd2b0_8000,     // mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8
            0xd400_0002,     // hvc #0
            0xd2b0_8000,     // fail: mov x0, #0x84000000
            0x9100_2400,     // add x0, x0, #9
            0xd400_0002,     // hvc #0
            0xd344_fc26,     // aff: lsr x6, x1, #4
            0x9ad5_20c6,     // lsl x6, x6, x21
            0x9240_0c22,     // and x2, x1, #15
            0xaa06_0042,     // orr x2, x2, x6
            0xd65f_03c0,     // ret
            0xd344_fc26,     // sgi: lsr x6, x1, #4
            0x9ad6_20c6,     // lsl x6, x6, x22
            0x9240_0c27,     // and x7, x1, #15
            0xd280_0028,     // mov x8, #1
            0x9ac7_2108,     // lsl x8, x8, x7
            0xaa06_0108,     // orr x8, x8, x6
            0xb268_0108,     // orr x8, x8, #0x1000000
            0xd503_3f9f,     // dsb sy
            0xd518_cba8,     // msr icc_sgi1r_el1, x8
            0xd503_3fdf,     // isb
            0xd65f_03c0,     // ret
        ];
        // By what a number's upper part is shifted: in MPIDR_EL1, and in an SGI, whose list has the lower part.
        let (affinity, sgi) = match guest {
            abi::CPUS_IN_A_ROW => (4, 44),
            _ => (8, 16),
        };
        let mut machine = Machine::new(flat(&file("ROOTSTOCK_MONITOR")).unwrap());
        (machine.cpus, machine.cpu_numbers) = (cpus, numbers);
        (machine.heap, machine.cache) = (heap << 20, cache << 20);
        machine.own_cpu = false;
        machine.arm_x0 = u64::from(cpus | affinity << 8 | sgi << 16);
        let bytes = program.iter().flat_map(|word| word.to_le_bytes()).collect();
        machine.load.push((machine.arm_entry, bytes));
        machine.run().unwrap()
    }

    /// macOS judges by it whether it is an Apple CPU, and Linux which chip's faults to work around.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: its `virt` names no other CPU"]
    fn a_guest_reads_whose_cpu_the_machine_says_that_it_has() {
        let program = [
            0xd538_0001_u32, // mrs x1, midr_el1
            0xeb00_003f,     // cmp x1, x0
            0x5400_0081,     // b.ne 1f
            0xd2b0_8000,     // mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8
            0xd400_0002,     // hvc #0
            0xd2b0_8000,     // 1: mov x0, #0x84000000
            0x9100_2400,     // add x0, x0, #9
            0xd400_0002,     // hvc #0
        ];
        for (named, reads) in [(0, 0xf_0000_u64), (0x610f_0000, 0x610f_0000)] {
            let mut machine = Machine::new(flat(&file("ROOTSTOCK_MONITOR")).unwrap());
            (machine.midr, machine.arm_x0) = (named, reads);
            let bytes = program.iter().flat_map(|word| word.to_le_bytes()).collect();
            machine.load.push((machine.arm_entry, bytes));
            let outcome = machine.run().unwrap();
            assert_eq!(outcome.end, End::Off, "{named:#x}: {}", outcome.log);
        }
    }

    /// macOS numbers up to 32 vCPUs in a row, and other systems by 16. With 64 it passes on four kinds of server CPU, but a host that is a
    /// virtual machine itself on a Xeon 6975P-C refuses then to enter some of them, with KVM's exit 9, so there is none here.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: its `virt` numbers them by 16 alone"]
    fn more_than_16_vcpus_are_started_and_reached_by_their_numbers() {
        for numbers in [abi::CPUS_BY_16, abi::CPUS_IN_A_ROW] {
            for cpus in [2, 16, 17, 18, 24, 32] {
                let outcome = ring(cpus, numbers, numbers, LEAST);
                assert_eq!(outcome.end, End::Off, "{cpus}, {numbers}: {}", outcome.log);
                // A user whose macOS stops for it finds the reason in the log.
                assert_eq!(
                    outcome.log.contains("vCPUs numbered by 16"),
                    cpus > 16 && numbers == abi::CPUS_BY_16,
                    "{}",
                    outcome.log
                );
                println!("{cpus} vCPUs, numbered {numbers}: {:?}", outcome.ran);
            }
        }
    }

    /// Or it would end somewhere in the middle, as one of them is started.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it decides how much memory the monitor has"]
    fn more_vcpus_than_the_monitors_memory_is_enough_for_are_refused_by_name() {
        let outcome = ring(24, abi::CPUS_BY_16, abi::CPUS_BY_16, [64; 2]);
        assert_eq!(outcome.end, End::Crash, "{}", outcome.log);
        let why = "too little for 24 vCPUs: it needs more memory, or the machine fewer of them";
        assert!(outcome.log.contains(why), "{}", outcome.log);
    }

    /// The guest is told nothing but "invalid parameters", and mostly gives up. A user then sees a machine that starts again and again.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: its `virt` numbers them by 16 alone"]
    fn a_guest_that_numbers_its_vcpus_otherwise_is_told_of_in_the_log() {
        for (guest, numbers, asked, last) in [
            (abi::CPUS_IN_A_ROW, abi::CPUS_BY_16, "0x10", "0x101"),
            (abi::CPUS_BY_16, abi::CPUS_IN_A_ROW, "0x100", "0x11"),
        ] {
            let outcome = ring(18, guest, numbers, LEAST);
            assert_eq!(outcome.end, End::Reset, "{}", outcome.log);
            let line = format!(
                "a CPU that it calls {asked}, and there is none: this machine has 18, and the last one is {last}"
            );
            assert!(outcome.log.contains(&line), "{}", outcome.log);
            assert!(
                outcome.log.contains("the ARM system resets the machine"),
                "{}",
                outcome.log
            );
        }
        let refused = ring(2, abi::CPUS_BY_16, 7, LEAST);
        assert!(
            refused.log.contains("numbered in the way 7"),
            "{}",
            refused.log
        );
    }

    /// Two vCPUs read the counter, each against what both have seen before. One does nothing else; the other sleeps for its timer 50
    /// times, for 0.96 s together, and then reads 2,000 times each: with one reading it could be half a microsecond ahead unseen. In the
    /// middle of that the host sleeps, and its own counter runs on by three minutes, or goes back by as many. The guest starts the machine
    /// anew if it sees time go back or jump by a minute, or if its timer is early or a minute late.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: the host's clock doesn't jump there"]
    fn a_guest_sees_nothing_of_the_hosts_sleep() {
        let program = [
            0x1000_08f4_u32, // adr x20, 8f
            0xaa1f_03f3,     // mov x19, xzr
            0xd2b8_8000,     // mov x0, #0xc4000000
            0x9100_0c00,     // add x0, x0, #3: CPU_ON
            0xd280_0021,     // mov x1, #1
            0x1000_0562,     // adr x2, 3f
            0xaa1f_03e3,     // mov x3, xzr
            0xd400_0002,     // hvc #0
            0xd2a1_0002,     // mov x2, #0x8000000: the distributor
            0x5280_0243,     // mov w3, #0x12
            0xb900_0043,     // str w3, [x2]: GICD_CTLR
            0x9142_8042,     // add x2, x2, #0xa0, lsl #12: the redistributor
            0xb900_145f,     // str wzr, [x2, #0x14]: GICR_WAKER
            0x9140_4042,     // add x2, x2, #0x10, lsl #12
            0x1280_0003,     // mov w3, #-1
            0xb900_8043,     // str w3, [x2, #0x80]: GICR_IGROUPR0
            0x52a1_0003,     // mov w3, #0x8000000: the virtual timer
            0xb901_0043,     // str w3, [x2, #0x100]: GICR_ISENABLER0
            0xd280_1fe3,     // mov x3, #0xff
            0xd518_4603,     // msr icc_pmr_el1, x3
            0xd280_0026,     // mov x6, #1
            0xd518_cce6,     // msr icc_igrpen1_el1, x6
            0xd280_064a,     // mov x10, #50: rounds
            0xd53b_e04b,     // 1: mrs x11, cntvct_el0
            0xd2a0_00ec,     // mov x12, #0x70000: 19 ms
            0x8b0c_016b,     // add x11, x11, x12
            0xd51b_e34b,     // msr cntv_cval_el0, x11
            0xd51b_e326,     // msr cntv_ctl_el0, x6
            0xd503_207f,     // 2: wfi
            0xd280_fa0f,     // mov x15, #2000
            0x9400_0016,     // 9: bl 5f
            0xf100_05ef,     // subs x15, x15, #1
            0x54ff_ffc1,     // b.ne 9b
            0xd53b_e32c,     // mrs x12, cntv_ctl_el0
            0x3617_ff4c,     // tbz x12, #2, 2b: not due yet
            0xd503_3fdf,     // isb
            0xd53b_e049,     // mrs x9, cntvct_el0
            0xeb0b_013f,     // cmp x9, x11
            0x5400_03c3,     // b.lo 7f
            0xcb0b_0129,     // sub x9, x9, x11
            0xeb0d_013f,     // cmp x9, x13
            0x5400_0368,     // b.hi 7f
            0xd51b_e33f,     // msr cntv_ctl_el0, xzr
            0xf100_054a,     // subs x10, x10, #1
            0x54ff_fd61,     // b.ne 1b
            0xd2b0_8000,     // mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8: SYSTEM_OFF
            0xd400_0002,     // hvc #0
            0x1000_02f4,     // 3: adr x20, 8f
            0xd280_0113,     // mov x19, #8
            0x9400_0002,     // 4: bl 5f
            0x17ff_ffff,     // b 4b
            0xd2aa_ba8d,     // 5: mov x13, #0x55d40000: 60 s
            0xd27d_026e,     // eor x14, x19, #8
            0xf873_6a87,     // ldr x7, [x20, x19]
            0xf86e_6a88,     // ldr x8, [x20, x14]
            0xd503_3fdf,     // isb
            0xd53b_e049,     // mrs x9, cntvct_el0
            0xeb07_013f,     // cmp x9, x7
            0x5400_0123,     // b.lo 7f
            0xeb08_013f,     // cmp x9, x8
            0x5400_00e3,     // b.lo 7f
            0xb400_0087,     // cbz x7, 6f
            0xcb07_0127,     // sub x7, x9, x7
            0xeb0d_00ff,     // cmp x7, x13
            0x5400_0068,     // b.hi 7f
            0xf833_6a89,     // 6: str x9, [x20, x19]
            0xd65f_03c0,     // ret
            0xd2b0_8000,     // 7: mov x0, #0x84000000
            0x9100_2400,     // add x0, x0, #9: SYSTEM_RESET
            0xd400_0002,     // hvc #0
        ];
        let bytes: Vec<u8> = program.iter().flat_map(|word| word.to_le_bytes()).collect();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        for seconds in [180, -180] {
            let mut machine = Machine::new(monitor.clone());
            machine.cpus = 2;
            machine.arm_entry = machine.ram.at + 0x8000;
            machine.load.push((machine.arm_entry, bytes.clone()));
            machine.host_sleeps = Some((Duration::from_millis(400), seconds));
            let outcome = machine.run().unwrap();
            if outcome.end != End::Off {
                let host = counters::compared();
                // Then the guest saw what any program sees there, and such a host has no answer.
                if host.is_out_of_step && outcome.end == End::Reset {
                    println!("{seconds} s: not to be asked here\n{}", host.text);
                    return;
                }
                panic!(
                    "{seconds} s: {:?}\n{}\n{}",
                    outcome.end, outcome.log, host.text
                );
            }
            println!("{seconds} s: ran {:?}", outcome.ran);
            // Its own 0.96 s, and the 0.3 s in which no vCPU ran.
            assert!(outcome.ran > Duration::from_millis(1250));
        }
    }

    /// The host fetches memory for a vCPU from a slow disk, and KVM keeps it out of the guest for that long, without a word to the others. Then a
    /// `dsb` behind a `TLBI` doesn't wait for it: a user's machine stood still for half a second at a time, as all vCPUs waited for the one that
    /// did. Here the second vCPU does nothing but count, and is out every other 100 ms. The first is done once that count has stood still for over
    /// 49 ms eight times in a row, and it did a hundred `dsb`s in each of them. If they wait for the second, that is one or two, however little CPU
    /// the host has for either. But nobody waits for one that is out while it is in the monitor, so once says nothing.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: nothing keeps a vCPU out there"]
    fn nobody_waits_for_a_vcpu_that_the_host_keeps_out_of_the_guest() {
        const SECOND: u64 = 24_000_000;
        let program = [
            0xaa00_03ed_u32, // mov x13, x0: for how long
            0xd2b8_8000,     // mov x0, #0xc4000000
            0x9100_0c00,     // add x0, x0, #3: CPU_ON
            0xd280_0021,     // mov x1, #1
            0x1000_05a2,     // adr x2, 7f
            0xaa1f_03e3,     // mov x3, xzr
            0xd400_0002,     // hvc #0
            0x1007_ff2c,     // adr x12, #0x10000 behind the first of these: where the second counts
            0xf940_0189,     // 0: ldr x9, [x12]
            0xb4ff_ffe9,     // cbz x9, 0b
            0xd53b_e04e,     // mrs x14, cntvct_el0
            0xd280_000f,     // mov x15, #0: in a row
            0xd2a0_0245,     // mov x5, #0x120000: 49 ms
            0xf940_018b,     // 1: ldr x11, [x12]
            0xd53b_e050,     // mrs x16, cntvct_el0
            0xd280_000a,     // mov x10, #0: how many dsbs since the count stands
            0xd508_831f,     // 2: tlbi vmalle1is
            0xd503_3b9f,     // dsb ish
            0x9100_054a,     // add x10, x10, #1
            0xd503_3fdf,     // isb
            0xd53b_e049,     // mrs x9, cntvct_el0
            0xcb0e_0131,     // sub x17, x9, x14
            0xeb0d_023f,     // cmp x17, x13
            0x5400_02e2,     // b.hs 6f
            0xf940_0191,     // ldr x17, [x12]
            0xeb0b_023f,     // cmp x17, x11
            0x54ff_fec0,     // b.eq 2b
            0xcb10_0131,     // sub x17, x9, x16
            0xeb05_023f,     // cmp x17, x5
            0x5400_00e2,     // b.hs 4f
            0xd503_3fdf,     // 3: isb
            0xd53b_e051,     // mrs x17, cntvct_el0
            0xcb09_0231,     // sub x17, x17, x9
            0xf107_823f,     // cmp x17, #480: 20 us, for the second to go on
            0x54ff_ff83,     // b.lo 3b
            0x17ff_ffea,     // b 1b
            0xf101_915f,     // 4: cmp x10, #100
            0x5400_0062,     // b.hs 5f
            0xd280_000f,     // mov x15, #0
            0x17ff_ffe6,     // b 1b
            0x9100_05ef,     // 5: add x15, x15, #1
            0xf100_21ff,     // cmp x15, #8
            0x54ff_fc63,     // b.lo 1b
            0xd2b0_8000,     // mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8: SYSTEM_OFF
            0xd400_0002,     // hvc #0
            0xd2b0_8000,     // 6: mov x0, #0x84000000
            0x9100_2400,     // add x0, x0, #9: SYSTEM_RESET
            0xd400_0002,     // hvc #0
            0x1007_f9ec,     // 7: adr x12, #0x10000 behind the first of these
            0xf940_0189,     // 8: ldr x9, [x12]
            0x9100_0529,     // add x9, x9, #1
            0xf900_0189,     // str x9, [x12]
            0x17ff_fffd,     // b 8b
        ];
        let bytes: Vec<u8> = program.iter().flat_map(|word| word.to_le_bytes()).collect();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        // With nothing at all to go by, it waits: so the program does see it.
        for (without_hyperv, seconds, end) in [(false, 60, End::Off), (true, 5, End::Reset)] {
            let mut machine = Machine::new(monitor.clone());
            machine.cpus = 2;
            machine.arm_entry = machine.ram.at + 0x8000;
            machine.arm_x0 = seconds * SECOND;
            machine.load.push((machine.arm_entry, bytes.clone()));
            machine.without_steal_time = true;
            machine.without_hyperv = without_hyperv;
            machine.keeps_out = Some((1, Duration::from_millis(100)));
            let outcome = machine.run().unwrap();
            assert_eq!(outcome.end, end, "{}\n{}", outcome.log, outcome.cpus);
        }
    }

    /// All of macOS stood still for 5 s, as one vCPU read a clock and QEMU answered late, and every other one's `dsb` waited for that. The
    /// case has a device that takes 200 ms each time, five times in each part, and one vCPU with a `TLBI` and its `dsb` each millisecond. If
    /// they wait for the device, there are ten of those in a part.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: its `virt` has no such device"]
    fn nobody_waits_for_a_device_that_answers_late() {
        let console = goes_through("late");
        let times: Vec<u64> = console
            .lines()
            .filter_map(|line| line.split_once("us at most, of ")?.1.split_once(';'))
            .map(|(times, _)| times.parse().unwrap())
            .collect();
        // Three TLBIs, and a pair of exclusives that has to be alone.
        assert_eq!(times.len(), 4, "{console}");
        assert!(times.iter().all(|&times| times > 50), "{console}");
    }

    /// Runs one of the cases, and gives what it says.
    fn goes_through(case: &str) -> String {
        console_and_log(case).0
    }

    /// The same, and what the monitor's log says.
    fn console_and_log(case: &str) -> (String, String) {
        let number = CASES.iter().position(|of| of.name == case).unwrap();
        let mut machine = Machine::new(flat(&file("ROOTSTOCK_MONITOR")).unwrap());
        machine.cpus = CASES[number].cpus;
        machine.ram = Span {
            at: RAM,
            len: RAM_LEN,
        };
        machine.load.push((LOAD, file("ROOTSTOCK_BARE")));
        machine.arm_entry = LOAD;
        machine.arm_x0 = (PROGRAMS.len() + number) as u64;
        let Outcome {
            end, console, log, ..
        } = machine.run().unwrap();
        assert_eq!(end, End::Off, "{console}\n{log}");
        (console, log)
    }

    /// How a program counts who holds its objects, where it is built for chips without atomic instructions: a pair of exclusives with a load in
    /// between, at every turn. That has to go by without anybody else noticing. When each of them had all other vCPUs out of its way, a whole
    /// machine was five times as slow. It is told by counts, as times say nothing on a host with other work.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn whoever_counts_holders_of_objects_stops_no_other_vcpu() {
        stops_no_other_vcpu("retain", " holders counted");
    }

    /// The same for whoever writes what it has loaded from elsewhere, as compilers make it of an update of a word.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn whoever_writes_what_it_loaded_from_elsewhere_stops_no_other_vcpu() {
        let console = stops_no_other_vcpu("write", " words written");
        assert!(console.contains("0 words are wrong;"), "{console}");
    }

    /// The others stay in ARM code while this case does its pairs, whose number is in the line that ends so.
    fn stops_no_other_vcpu(case: &str, end: &str) -> String {
        let (console, log) = console_and_log(case);
        let number = |line: &str, before: &str, behind: &str| -> Option<u64> {
            let (_, rest) = line.split_once(before)?;
            rest.split_once(behind)?.0.parse().ok()
        };
        let all = (console.lines())
            .find_map(|line| line.strip_suffix(end)?.rsplit(' ').next()?.parse().ok());
        let all: u64 = all.unwrap_or_else(|| panic!("{console}"));
        let alone: u64 = (log.lines())
            .filter_map(|line| number(line, "alone for a pair of exclusives ", " times"))
            .sum();
        // One that an interrupt cuts in two may need it.
        assert!(alone * 1000 < all, "{alone} of {all}\n{console}\n{log}");
        assert!(all > 100_000, "{console}");
        console
    }

    /// A pair of exclusives with another load between them needs all others out of its way for a moment. Nothing may come of that for long
    /// if one vCPU after the other has it.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn eight_vcpus_get_all_their_pairs_at_one_address_done() {
        let console = goes_through("pairs");
        assert!(console.contains("32000 of 32000 pairs"), "{console}");
    }

    /// Runs a program given by its words, each part at its place behind the first instruction.
    fn runs_to_its_end(parts: &[(u64, &[u32])]) {
        let mut machine = Machine::new(flat(&file("ROOTSTOCK_MONITOR")).unwrap());
        // QEMU has its device tree in the first MiB.
        machine.arm_entry = machine.ram.at + (2 << 20);
        for (at, words) in parts {
            let bytes = words.iter().flat_map(|word| word.to_le_bytes()).collect();
            machine.load.push((machine.arm_entry + at, bytes));
        }
        let outcome = machine.run().unwrap();
        assert_eq!(outcome.end, End::Off, "{}\n{}", outcome.log, outcome.cpus);
    }

    /// A program at the end of the memory, for sizes around and far above 32 GiB, from which on the monitor's table of all pages is larger than any
    /// block of its heap. The host gives only what is touched.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it asks the host for all of the memory at once"]
    fn a_machine_may_have_more_than_32_gib_of_memory() {
        const CODE: [u32; 9] = [
            0x1000_8001, // adr x1, 0x1000 further on
            0xd282_4682, // mov x2, #0x1234
            0xf900_0022, // str x2, [x1]
            0xf940_0023, // ldr x3, [x1]
            0xcb02_0063, // sub x3, x3, x2
            0xb500_0003, // cbnz x3, . : for ever if it is another
            0xd2b0_8000, // mov x0, #0x84000000
            0x9100_2000, // add x0, x0, #8: SYSTEM_OFF
            0xd400_0002, // hvc #0
        ];
        for gib in [31, 32, 33, 70, 191] {
            let mut machine = Machine::new(flat(&file("ROOTSTOCK_MONITOR")).unwrap());
            of_size(&mut machine, gib);
            machine.arm_entry = machine.ram.at + machine.ram.len - (2 << 20);
            let bytes = CODE.iter().flat_map(|word| word.to_le_bytes()).collect();
            machine.load.push((machine.arm_entry, bytes));
            let outcome = machine.run().unwrap();
            let told = format!("{gib} GiB\n{}\n{}", outcome.log, outcome.cpus);
            assert_eq!(outcome.end, End::Off, "{told}");
        }
    }

    /// What it can't have it says in a sentence, before the guest does anything.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it asks the host for all of the memory at once"]
    fn a_machine_whose_memory_does_not_fit_says_why() {
        // MiB, vCPUs, the monitor's heap in MiB.
        for (mib, cpus, heap, says) in [
            (1025, 1, 64, "it takes whole pieces of 2 MiB"),
            (192 << 10, 1, 1024, "192 GiB of memory: 191 GiB is the most"),
            (
                70 << 10,
                32,
                256,
                "too little for a guest with 70 GiB of memory and 32 vCPUs",
            ),
        ] {
            let mut machine = Machine::new(flat(&file("ROOTSTOCK_MONITOR")).unwrap());
            machine.ram.len = mib << 20;
            (machine.cpus, machine.heap) = (cpus, heap << 20);
            machine.own_cpu = false;
            let outcome = machine.run().unwrap();
            assert_eq!(outcome.end, End::Crash, "{}", outcome.log);
            assert!(outcome.log.contains(says), "{}", outcome.log);
        }
    }

    /// Has a machine with so much memory, and its monitor with what it needs for that: 8 bytes for each 4 KiB, as long as half of it is for the code.
    fn of_size(machine: &mut Machine<'_>, gib: u64) {
        machine.ram.len = gib << 30;
        machine.heap = (256 << 20) + (machine.ram.len / 256).next_multiple_of(2 << 20);
    }

    /// Each vCPU enters a line of instructions at every one of them. That is a unit for each, most with 512 instructions, and all
    /// together need more than the monitor has for them. The second start finds more of them in the file than it may have at hand.
    ///
    /// `line` is how many, and `mib` how much memory there is for the monitor's heap, and as much again for the code.
    fn does_not_fit(cpus: u32, line: usize, mib: u64, starts: RangeInclusive<u32>) {
        const MIB: u64 = 1 << 20;
        let start = [
            0xd280_0013_u32 | (cpus - 1) << 5, // mov x19, #(cpus - 1)
            0xd2b8_8000,                       // 1: mov x0, #0xc4000000
            0x9100_0c00,                       // add x0, x0, #3: CPU_ON
            0xaa13_03e1,                       // mov x1, x19
            0x1000_00a2,                       // adr x2, 2f
            0xb400_0093,                       // cbz x19, 2f
            0xd400_0002,                       // hvc #0
            0xd100_0673,                       // sub x19, x19, #1
            0x17ff_fff9,                       // b 1b
            0xd503_201f,                       // 2: nop
            0x1000_06d5,                       // adr x21, the line
            0xd280_0016 | (line as u32) << 5,  // mov x22, #line
            0xd280_0000,                       // 3: mov x0, #0
            0xd63f_02a0,                       // blr x21
            0xeb16_001f,                       // cmp x0, x22
            0x5400_01a1,                       // b.ne 5f
            0x9100_12b5,                       // add x21, x21, #4
            0xd100_06d6,                       // sub x22, x22, #1
            0xb5ff_ff56,                       // cbnz x22, 3b
            0xd503_201f,                       // nop
            0xd503_201f,                       // nop
            0xd538_00a1,                       // mrs x1, mpidr_el1
            0xf240_1c3f,                       // tst x1, #0xff
            0xd2b0_8000,                       // mov x0, #0x84000000
            0x9100_2000,                       // add x0, x0, #8: SYSTEM_OFF
            0x5400_0040,                       // b.eq 4f
            0xd100_1800,                       // sub x0, x0, #6: CPU_OFF
            0xd400_0002,                       // 4: hvc #0
            0xd2b0_8000,                       // 5: mov x0, #0x84000000
            0x9100_2400,                       // add x0, x0, #9: SYSTEM_RESET
            0xd400_0002,                       // hvc #0
        ];
        let mut words = start.to_vec();
        words.resize(64, 0);
        words.resize(64 + line, 0x9100_0400); // add x0, x0, #1
        words.push(0xd65f_03c0); // ret
        let bytes: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let path = new_path(&format!("line-{cpus}-{line}"));
        for start in starts {
            let mut machine = Machine::new(monitor.clone());
            (machine.heap, machine.cache) = (mib * MIB, mib * MIB);
            machine.cpus = cpus;
            machine.store = Some(path.clone());
            machine.arm_entry = machine.ram.at + 0x8000;
            machine.load.push((machine.arm_entry, bytes.clone()));
            let outcome = machine.run().unwrap();
            let log = format!("{}\n{}", outcome.log, outcome.cpus);
            assert_eq!(outcome.end, End::Off, "{log}");
            show_counts(&outcome.log);
            // Or it says nothing of a heap that is full, and nobody would see it after a change of sizes.
            // What is kept about units or their code: with four vCPUs either runs full first.
            let told = |line: &str, before: &str| {
                let line = outcome.log.lines().find_map(|told| told.split_once(line));
                let number = line.and_then(|(_, line)| line.split_once(before));
                let number = number.and_then(|(_, line)| line.split([' ', ',']).next());
                number
                    .and_then(|number| number.parse::<usize>().ok())
                    .unwrap_or_else(|| panic!("no {before}: {log}"))
            };
            let gone = told("monitor: room", ": ");
            let least = told("monitor: heap", ": ");
            let work = told("monitor: heap", ", of ");
            let [read, left] =
                ["pages: ", "lost: "].map(|what| told("of the translation file: ", what));
            println!(
                "vCPUs: {cpus}, start {start}: {:?}, {gone} units went, pages were read {read} times, {left} units left out, {least} bytes of the heap were left",
                outcome.took
            );
            // Whoever makes a unit then can't be refused, and asks for more than one thing.
            assert!(least > work / 4, "{least} of {work} bytes were left: {log}");
            assert!(gone > line / 4, "{gone} units went: does it all fit? {log}");
            // The file has more of a page than may be at hand, and is not asked for the page again at each of its units.
            assert!(
                start == 1 || left > line / 4,
                "{left} units had no room: {log}"
            );
            assert!(read < line / 4, "pages were read {read} times: {log}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it decides how much memory the monitor has"]
    fn code_that_does_not_fit_in_the_monitors_heap_runs_all_the_same_on_one_vcpu() {
        does_not_fit(1, 10_240, 32, 1..=2);
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it decides how much memory the monitor has"]
    fn code_that_does_not_fit_in_the_monitors_heap_runs_all_the_same_on_four_vcpus() {
        does_not_fit(4, 10_240, 32, 1..=2);
    }

    /// With twice the heap and code for more than twice as long a line, less of the heap was left at the least than in the test above: 0.6 to
    /// 2.7 MiB of 64 where that had 2.5 to 5.1 of 32.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it decides how much memory the monitor has"]
    fn code_that_does_not_fit_in_the_monitors_heap_leaves_enough_of_a_larger_one() {
        does_not_fit(4, 16_384, 64, 1..=1);
    }

    /// After a system call that the monitor did without leaving translated code, an exception whose handler
    /// returns straight into EL0 finds the CPU as it was: here the one of a full return stack.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn a_program_that_calls_deeper_than_its_return_stack_goes_on_after_a_system_call() {
        // To EL0, with a vector table at 0x800.
        let entry = [
            0x1000_4001_u32, // adr x1, #0x800
            0xd518_c001,     // msr vbar_el1, x1
            0x9120_0022,     // add x2, x1, #0x800
            0xd518_4022,     // msr elr_el1, x2
            0xd518_401f,     // msr spsr_el1, xzr
            0xd280_0060,     // mov x0, #3
            0xd69f_03e0,     // eret
        ];
        // An exception from EL0: SYSTEM_OFF once x0 is 0.
        let vector = [
            0xb400_0040_u32, // cbz x0, 1f
            0xd69f_03e0,     // eret
            0xd2b0_8000,     // 1: mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8
            0xd400_0002,     // hvc #0
        ];
        let program = [
            0xd400_0001_u32, // 1: svc #0
            0xd284_0001,     // mov x1, #0x2000
            0xd100_0421,     // 2: sub x1, x1, #1
            0xb400_0041,     // cbz x1, 3f
            0x97ff_fffe,     // bl 2b
            0xd100_0400,     // 3: sub x0, x0, #1
            0xb5ff_ff40,     // cbnz x0, 1b
            0xd400_0021,     // svc #1
        ];
        runs_to_its_end(&[(0, &entry), (0xc00, &vector), (0x1000, &program)]);
    }

    /// The handler of a system call sends its own vCPU an interrupt, which is masked there. It comes before
    /// the first instruction behind the system call, although 99 returns before it took none.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn an_interrupt_masked_in_a_system_call_is_taken_at_its_return() {
        // To EL0, with a vector table at 0x800 and the interrupt controller on.
        let entry = [
            0x1000_4001_u32, // adr x1, #0x800
            0xd518_c001,     // msr vbar_el1, x1
            0xd2a1_0002,     // mov x2, #0x8000000: the distributor
            0x5280_0243,     // mov w3, #0x12
            0xb900_0043,     // str w3, [x2]: GICD_CTLR
            0x9142_8042,     // add x2, x2, #0xa0000: the redistributor
            0xb900_145f,     // str wzr, [x2, #0x14]: GICR_WAKER
            0x9140_4042,     // add x2, x2, #0x10000
            0x1280_0003,     // mov w3, #-1
            0xb900_8043,     // str w3, [x2, #0x80]: GICR_IGROUPR0
            0x5280_0023,     // mov w3, #1
            0xb901_0043,     // str w3, [x2, #0x100]: GICR_ISENABLER0
            0xd280_1fe3,     // mov x3, #0xff
            0xd518_4603,     // msr icc_pmr_el1, x3
            0xd280_0026,     // mov x6, #1
            0xd518_cce6,     // msr icc_igrpen1_el1, x6
            0x9120_0027,     // add x7, x1, #0x800
            0xd518_4027,     // msr elr_el1, x7
            0x9100_10e7,     // add x7, x7, #4
            0xd518_401f,     // msr spsr_el1, xzr
            0xd280_0c80,     // mov x0, #100
            0xd280_0005,     // mov x5, #0
            0xd69f_03e0,     // eret
        ];
        let system_call = [
            0xd100_0400_u32, // sub x0, x0, #1
            0xb500_0060,     // cbnz x0, 1f
            0xd518_cba6,     // msr icc_sgi1r_el1, x6
            0xd503_3fdf,     // isb
            0xd69f_03e0,     // 1: eret
        ];
        // SYSTEM_OFF if it is where and when it should be, or else SYSTEM_RESET.
        let interrupt = [
            0xd538_402a_u32, // mrs x10, elr_el1
            0xeb07_015f,     // cmp x10, x7
            0xd101_8ca5,     // sub x5, x5, #99
            0xfa40_08a0,     // ccmp x5, #0, #0, eq
            0xd2b0_8000,     // mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8
            0x9a80_0400,     // cinc x0, x0, ne
            0xd400_0002,     // hvc #0
        ];
        let program = [
            0xd400_0001_u32, // 1: svc #0
            0x9100_04a5,     // add x5, x5, #1
            0x17ff_fffe,     // b 1b
        ];
        runs_to_its_end(&[
            (0, &entry),
            (0xc00, &system_call),
            (0xc80, &interrupt),
            (0x1000, &program),
        ]);
    }

    /// The machine has the AES engine that macOS's has, with other keys. The program is a case, as no chip has its answer.
    fn with_engine(which: u64) -> Machine<'static> {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let mut machine = Machine::new(monitor);
        let place = CASES.iter().position(|case| case.name == ENGINE).unwrap();
        machine.cpus = CASES[place].cpus;
        machine.ram = Span {
            at: RAM,
            len: RAM_LEN,
        };
        machine.load.push((LOAD, file("ROOTSTOCK_BARE")));
        machine.arm_entry = LOAD;
        machine.arm_x0 = (COMPARED + which) << 32 | (PROGRAMS.len() + place) as u64;
        machine.engine = abi::Engine {
            at: 0x3022_0000,
            spi: 18,
            keys: 1,
            ..abi::Engine::default()
        };
        machine.engine.key[0] = abi::EngineKey {
            name: 1,
            bits: 256,
            key: std::array::from_fn(|n| n as u8),
        };
        machine
    }

    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: its `virt` has no AES engine"]
    fn the_monitor_is_the_aes_engine_and_another_vcpu_sees_the_data_at_the_interrupt() {
        let outcome = with_engine(0).run().unwrap();
        assert_eq!(outcome.end, End::Off, "{}{}", outcome.log, outcome.cpus);
        println!("{}", outcome.console);
        let of = |what: &str| {
            let line = outcome.console.lines().find(|line| line.contains(what));
            line.unwrap_or_else(|| panic!("nothing about {what}"))
        };
        // The key 0 to 31, and the first block is 0 once it is chained to the beginning.
        assert!(
            of("the one of zeros")
                .contains("[f2, 90, 00, b6, 2a, 49, 9f, d0, a9, f3, 9a, 6a, dd, 2e, 77, 80]")
        );
        assert!(
            of("back in its place")
                .contains("[00, 01, 02, 03, 04, 05, 06, 07, 08, 09, 0a, 0b, 0c, 0d, 0e, 0f]")
        );
        assert!(of("another vCPU").contains("500 of 500"));
    }

    /// The program compares what the registers say of half precision with X0, behind two instructions of it.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: its `virt` has no AES engine"]
    fn only_a_machine_for_macos_is_told_of_half_precision_and_any_can_use_it() {
        let program = [
            0xd2a0_0602_u32, // mov x2, #0x300000
            0xd518_1042,     // msr cpacr_el1, x2
            0xd503_3fdf,     // isb
            0x1ee2_2820,     // fadd h0, h1, h2
            0x0e22_ec20,     // fmlal v0.2s, v1.2h, v2.2h
            0xd538_0401,     // mrs x1, id_aa64pfr0_el1
            0xd350_5c21,     // ubfx x1, x1, #16, #8
            0xd538_0602,     // mrs x2, id_aa64isar0_el1
            0xd370_cc42,     // ubfx x2, x2, #48, #4
            0xaa02_2021,     // orr x1, x1, x2, lsl #8
            0xeb00_003f,     // cmp x1, x0
            0xd2b0_8000,     // mov x0, #0x84000000
            0x9100_2000,     // add x0, x0, #8
            0x9a80_0400,     // cinc x0, x0, ne
            0xd400_0002,     // hvc #0
        ];
        for (engine, numbers, told) in [
            (0x3022_0000, abi::CPUS_BY_16, 0x111),
            (0, abi::CPUS_IN_A_ROW, 0x111),
            (0, abi::CPUS_BY_16, 0),
        ] {
            let mut machine = Machine::new(flat(&file("ROOTSTOCK_MONITOR")).unwrap());
            (machine.engine.at, machine.engine.spi) = (engine, 18);
            machine.cpu_numbers = numbers;
            machine.arm_x0 = told;
            let bytes = program.iter().flat_map(|word| word.to_le_bytes()).collect();
            machine.load.push((machine.arm_entry, bytes));
            let outcome = machine.run().unwrap();
            assert_eq!(
                outcome.end,
                End::Off,
                "{engine:#x}, {numbers}: {}",
                outcome.log
            );
        }
    }

    /// Most of its time the program is between two words of a command. The state has all that the engine was told, but not the machine's key.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: its `virt` has no AES engine"]
    fn a_machine_that_is_suspended_in_a_command_of_the_aes_engine_ends_it_in_another_monitor() {
        // 11 has keys that come with the command, too.
        for which in [0, 11] {
            // One that the program doesn't write anywhere, as it does with 0 to 31.
            let key: [u8; 32] = std::array::from_fn(|n| (n as u8).wrapping_mul(37) ^ 0xc9);
            let machine = || {
                let mut machine = with_engine(which);
                machine.engine.key[0].key = key;
                machine
            };
            let whole = machine().run().unwrap();
            assert_eq!(whole.end, End::Off, "{}{}", whole.log, whole.cpus);
            let (outcome, hops) = hop(machine, whole.ran, &mut seed(), |saved| {
                for word in key.as_chunks::<4>().0 {
                    let has = saved.state.windows(4).any(|bytes| bytes == word);
                    assert!(!has, "a key of the machine's is in its state");
                }
            });
            println!("{which} ran {:?}; suspended {hops} times", whole.ran);
            assert_eq!(outcome.end, End::Off, "{}{}", outcome.log, outcome.cpus);
            assert_eq!(outcome.console, whole.console);
        }
    }

    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; not in QEMU: its `virt` has no AES engine"]
    fn a_command_that_the_monitor_does_not_know_goes_to_the_vmm_behind_the_key() {
        let outcome = with_engine(2).run().unwrap();
        let End::Broken(why) = outcome.end else {
            panic!("ended by {:?}\n{}", outcome.end, outcome.log)
        };
        assert!(why.contains("0x30220200 (written: 0x11"), "{why}");
    }

    /// The program changes code 6000 times that its other vCPUs run, and each time waits until they have let go of the
    /// old one. If they kept the CPU meanwhile for as long as the host lets a thread run, that took 20 to 40 seconds of it.
    /// The time on the wall also says how much else the host has to do.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and the ARM programs: cargo xtask vm; in QEMU too"]
    fn vcpus_that_share_one_cpu_make_way_for_each_other() {
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let programs = file("ROOTSTOCK_BARE");
        let mut programs_by_number = PROGRAMS.iter().enumerate();
        let (number, program) = programs_by_number.find(|(_, p)| p.name == "code").unwrap();
        // SAFETY: asks for the CPU that this thread runs on.
        let cpu = unsafe { libc::sched_getcpu() };
        // SAFETY: a set of CPUs is bits, for which 0 is a value.
        let mut one: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        // SAFETY: the kernel's own number of a CPU is one that the set has room for.
        unsafe { libc::CPU_SET(cpu.try_into().unwrap(), &mut one) };
        // SAFETY: the set is read for its size. The machine's threads take it over from this one.
        let kept = unsafe { libc::sched_setaffinity(0, size_of_val(&one), &raw const one) };
        assert_eq!(kept, 0, "{}", std::io::Error::last_os_error());
        let before = used();
        let wrong = run(&monitor, &programs, number, program, |_| ());
        assert_eq!(wrong, None);
        let used = used() - before;
        println!("used the CPU for {used:?}");
        assert!(used < Duration::from_secs(10), "{used:?}");
    }

    /// How long this process has used CPUs.
    fn used() -> Duration {
        // SAFETY: numbers, for which 0 is a value.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `usage` is what it fills in.
        let told = unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) };
        assert_eq!(told, 0, "{}", std::io::Error::last_os_error());
        [usage.ru_utime, usage.ru_stime]
            .map(|time| Duration::new(time.tv_sec as u64, time.tv_usec as u32 * 1000))
            .iter()
            .sum()
    }

    /// The kernels (`Image-*`) of the directory `ROOTSTOCK_LINUX`, which is not part of the repository, and
    /// its `initramfs.cpio`. Without the variable `cargo xtask vm` leaves out the tests that ask for them, by the `linux_` that their names
    /// begin with.
    fn linux() -> (Vec<PathBuf>, Vec<u8>) {
        let directory = std::env::var_os("ROOTSTOCK_LINUX").expect("a directory with kernels");
        let directory = PathBuf::from(directory);
        let initramfs = std::fs::read(directory.join("initramfs.cpio")).unwrap();
        let files = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path());
        let is_kernel = |path: &PathBuf| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("Image-")
        };
        let mut kernels: Vec<_> = files.filter(is_kernel).collect();
        kernels.sort();
        assert!(!kernels.is_empty(), "no kernel in {}", directory.display());
        (kernels, initramfs)
    }

    fn number(variable: &str, otherwise: u32) -> u32 {
        std::env::var(variable).map_or(otherwise, |n| n.parse().unwrap())
    }

    /// The numbers of vCPUs that `ROOTSTOCK_LINUX_CPUS` lists, as in `1,4`.
    fn cpus(otherwise: &str) -> Vec<u32> {
        let list = std::env::var("ROOTSTOCK_LINUX_CPUS").unwrap_or_else(|_| otherwise.into());
        list.split(',').map(|n| n.parse().unwrap()).collect()
    }

    /// Each kernel with each number of vCPUs.
    fn each(kernels: &[PathBuf], cpus: &[u32]) -> Vec<(PathBuf, u32)> {
        let with = |kernel: &PathBuf| {
            cpus.iter()
                .map(|&n| (kernel.clone(), n))
                .collect::<Vec<_>>()
        };
        kernels.iter().flat_map(with).collect()
    }

    /// Every fourth of them from `first` on. As every second one, one half had all with four vCPUs, which take longest.
    fn quarter(kernels: &[PathBuf], first: usize) -> impl Iterator<Item = (PathBuf, u32)> {
        each(kernels, &cpus("1,4"))
            .into_iter()
            .skip(first)
            .step_by(4)
    }

    /// A machine that starts `kernel`. `ROOTSTOCK_STORE` names a directory for the translation files, one for each
    /// kernel; without it there is none.
    fn start(
        monitor: &[u8],
        (kernel, cpus): &(PathBuf, u32),
        initramfs: &[u8],
        more: &str,
    ) -> Machine<'static> {
        let mut machine = Machine::new(monitor.to_vec());
        machine.heap = heap();
        machine.cpus = *cpus;
        machine.store = std::env::var_os("ROOTSTOCK_STORE").map(|directory| {
            let name = kernel.file_name().unwrap();
            Path::new(&directory).join(name).with_extension("store")
        });
        let linux = Linux {
            kernel: std::fs::read(kernel).unwrap(),
            initramfs: initramfs.to_vec(),
            command_line: format!("console=ttyAMA0 earlycon panic=-1{more}"),
            place: 0,
        };
        machine.boot(linux)
    }

    /// The memory of the smallest machine that runs macOS: all of the ARM system's from 4 GiB on, and [`LEAST`] for the monitor.
    fn as_macos_has_it(machine: &mut Machine<'_>) {
        machine.ram.at = 4 << 30;
        [machine.heap, machine.cache] = LEAST.map(|mib| mib << 20);
    }

    /// What a monitor with its feature `counts` tells, and how deep the stacks of one with self-tests were used.
    fn show_counts(log: &str) {
        let is_shown = |line: &&str| line.contains("counts: ") || line.contains("stacks: ");
        let shown = log.lines().filter(is_shown);
        shown.for_each(|line| println!("{line}"));
        regions(log);
    }

    /// Whether it switched itself off, with [nothing wrong](is_right).
    fn is_well(outcome: &Outcome) -> bool {
        outcome.end == End::Off && is_right(outcome)
    }

    /// Waits for the line that the first programs of the initramfs end with.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and ROOTSTOCK_LINUX: cargo xtask vm; in QEMU too"]
    fn linux_runs_its_tests_and_switches_itself_off() {
        let (kernels, initramfs) = linux();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let mut failed = Vec::new();
        // A vCPU without work makes better code: one alone seldom has none.
        for guest in each(&kernels, &cpus("1,4")) {
            let mut machine = start(&monitor, &guest, &initramfs, "");
            if guest.1 > 1 && has_other_machines() {
                as_macos_has_it(&mut machine);
            }
            // The others have the timer that KVM makes for each CPU.
            machine.without_deadline = guest.1 == 1 && has_other_machines();
            let outcome = machine.listen(|line, _| println!("{line}")).run().unwrap();
            println!(
                "{}, vCPUs: {}: {:?} after {:?}",
                guest.0.display(),
                guest.1,
                outcome.end,
                outcome.took
            );
            show_counts(&outcome.log);
            if !is_well(&outcome) || !outcome.console.contains("guest: all is well") {
                println!("{}\n{}", outcome.log, outcome.cpus);
                failed.push(guest);
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
        ran_in_regions(3);
    }

    /// Linux takes what it needs from the end of its memory, and has 64 bytes for each page of it.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and ROOTSTOCK_LINUX: cargo xtask vm; not in QEMU: it asks the host for all of the memory at once"]
    fn linux_uses_more_than_32_gib_of_memory() {
        let (kernels, initramfs) = linux();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let mut machine = start(&monitor, &(kernels[0].clone(), 4), &initramfs, "");
        of_size(&mut machine, 33);
        let outcome = machine.listen(|line, _| println!("{line}")).run().unwrap();
        let is_done = outcome.console.contains("guest: all is well");
        let log = format!("{}\n{}", outcome.log, outcome.cpus);
        assert!(is_well(&outcome) && is_done, "{log}");
    }

    /// Linux writes an entry for each 4 KiB of its memory before it does anything else, through a window at the end of its addresses. One with 48 bits has
    /// that where x86 has no address, and a store there that is done by hand takes 3 us: 0.86 s for each GiB.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and ROOTSTOCK_LINUX: cargo xtask vm; not in QEMU: it asks the host for all of the memory at once"]
    fn linux_with_48_bits_has_mapped_8_gib_in_no_time() {
        let (kernels, initramfs) = linux();
        let is_wide = |kernel: &&PathBuf| kernel.to_string_lossy().ends_with("-48");
        let Some(kernel) = kernels.iter().find(is_wide) else {
            println!("no kernel with 48 bits");
            return;
        };
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let mut machine = start(&monitor, &(kernel.clone(), 4), &initramfs, "");
        of_size(&mut machine, 8);
        let (mut began, mut took) = (None, None);
        let outcome = machine
            .listen(|line, _| {
                if line.contains("Booting Linux") {
                    began = Some(Instant::now());
                } else if line.contains("Zone ranges") {
                    took = began.map(|began| began.elapsed());
                }
            })
            .run()
            .unwrap();
        let log = format!("{}\n{}", outcome.console, outcome.log);
        assert!(is_well(&outcome), "{log}");
        let took = took.unwrap_or_else(|| panic!("it has not said so:\n{log}"));
        println!("{took:?}");
        assert!(took < Duration::from_millis(1500), "{took:?}");
    }

    /// A program is moved to each vCPU in turn, for which the one before has to interrupt it.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and ROOTSTOCK_LINUX: cargo xtask vm; not in QEMU: its `virt` numbers them by 16 alone"]
    fn linux_uses_more_than_16_vcpus_in_both_numberings() {
        let (kernels, initramfs) = linux();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let of = [
            (17, abi::CPUS_BY_16),
            (24, abi::CPUS_BY_16),
            (18, abi::CPUS_IN_A_ROW),
            (32, abi::CPUS_IN_A_ROW),
            // With the monitor's own the most that there may be.
            (63, abi::CPUS_BY_16),
        ];
        for ((cpus, numbers), kernel) in of.into_iter().zip(kernels.iter().cycle()) {
            let guest = (kernel.clone(), cpus);
            let mut machine = start(&monitor, &guest, &initramfs, " guest.shell");
            machine.cpu_numbers = numbers;
            as_macos_has_it(&mut machine);
            // Each takes some 2 s. One once ran until the whole test was ended, and nobody knew which, nor what its vCPUs did.
            machine.limit = Duration::from_secs(60);
            let (mut ran, mut sent) = (None, None);
            let outcome = machine
                .listen(|line, control| {
                    if line == "guest: shell" {
                        let typed = "i=0; while [ $i -lt $(nproc) ] && taskset $(printf %x $((1 << i))) true; do i=$((i + 1)); done; echo ran on $i; grep IPI0: /proc/interrupts; exit\r";
                        control.send(typed.as_bytes()).unwrap();
                    }
                    if let Some(count) = line.strip_prefix("ran on ") {
                        ran = count.parse().ok();
                    }
                    if let Some(counts) = line.trim_start().strip_prefix("IPI0:") {
                        let counts = counts.split_whitespace().map_while(|n| n.parse::<u64>().ok());
                        sent = Some(counts.filter(|&count| count != 0).count());
                    }
                })
                .run()
                .unwrap();
            let name = format!("{}, {cpus} vCPUs, numbered {numbers}", kernel.display());
            // As for the test with a program: such a host refuses 64 at once, whatever they run.
            if cpus > 32
                && matches!(&outcome.end, End::Broken(why) if why.contains("refused to enter the guest"))
            {
                println!("{name}: not tried, {:?}", outcome.end);
                continue;
            }
            assert!(
                is_well(&outcome),
                "{name}: {:?}\n{}\n{}\n{}",
                outcome.end,
                outcome.console,
                outcome.log,
                outcome.cpus
            );
            // The kernel says for how many it has made room: no more than it was built for.
            let room = outcome.console.split_once(", CPUs=");
            let room = room.and_then(|(_, rest)| rest.split(',').next()?.parse().ok());
            let room: u32 = room.unwrap_or(cpus);
            assert!(
                room >= cpus,
                "{name}: this kernel is built for {room} CPUs. Make it anew by scripts/linux/build.sh, or take it out of ROOTSTOCK_LINUX"
            );
            assert_eq!(ran, Some(cpus), "{name}\n{}", outcome.console);
            // Whoever sends them all may get none itself.
            assert!(
                sent >= Some(cpus as usize - 1),
                "{name}: {sent:?}\n{}",
                outcome.console
            );
            println!("{name}: {:?}", outcome.ran);
        }
    }

    fn linux_suspended(first: usize) {
        let (kernels, initramfs) = linux();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let mut state = seed();
        let mut failed = Vec::new();
        for guest in quarter(&kernels, first) {
            let (_file, path) = in_memory();
            let machine = || {
                let mut machine = start(&monitor, &guest, &initramfs, "");
                machine.store = Some(path.clone());
                machine.store_len = 256 << 20;
                machine
            };
            let whole = machine().run().unwrap();
            assert!(is_well(&whole), "{}\n{}", whole.log, whole.cpus);
            assert!(has_left_all(&whole.log), "{guest:?}\n{}", whole.log);
            let ran = whole.ran;
            let mut file = Translated::default();
            let (had, _) = file.read(&path);
            assert!(had > 1 << 20, "{had} bytes of units: is it another form?");
            let (outcome, hops) = hop(machine, ran, &mut state, |_| ());
            // Each monitor that goes on takes its code from there. A slow host has it run code that didn't run before, so what counts is
            // what the file had already.
            let (added, again) = file.read(&path);
            println!(
                "{guest:?} ran {ran:?}; suspended {hops} times, {:?}, {added} bytes of translations added to {had}, {again} units again",
                outcome.end
            );
            assert!(
                again <= file.may_come_again(),
                "{guest:?}: {again} units again"
            );
            let well = outcome.console.contains("guest: all is well");
            if !is_well(&outcome) || !well || !has_left_all(&outcome.log) {
                println!("{}\n{}\n{}", outcome.console, outcome.log, outcome.cpus);
                failed.push(guest);
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    in_parts! { "needs /dev/kvm, the monitor and ROOTSTOCK_LINUX: cargo xtask vm; in QEMU too" linux_suspended:
        linux_that_is_suspended_again_and_again_runs_its_tests_to_the_end_1_of_4 0
        linux_that_is_suspended_again_and_again_runs_its_tests_to_the_end_2_of_4 1
        linux_that_is_suspended_again_and_again_runs_its_tests_to_the_end_3_of_4 2
        linux_that_is_suspended_again_and_again_runs_its_tests_to_the_end_4_of_4 3
    }

    /// Kernels of one source that were built in other ways have many functions in common, and other words around them. So have
    /// one's pages before and after it has fitted itself to its vCPUs.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and ROOTSTOCK_LINUX: cargo xtask vm; in QEMU too"]
    fn linux_takes_its_code_from_the_translation_file_that_other_kernels_have_filled() {
        let (kernels, initramfs) = linux();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let (_file, path) = in_memory();
        let mut file = Translated::default();
        let run = |file: &mut Translated, guest: (PathBuf, u32)| {
            let mut machine = start(&monitor, &guest, &initramfs, "");
            machine.store = Some(path.clone());
            machine.store_len = 256 << 20;
            let outcome = machine.run().unwrap();
            let (bytes, again) = file.read(&path);
            println!(
                "{guest:?}: {:?}, {bytes} bytes of units added, {again} units again",
                outcome.took
            );
            let well = outcome.console.contains("guest: all is well");
            let log = format!("{}\n{}\n{}", outcome.console, outcome.log, outcome.cpus);
            assert!(is_well(&outcome) && well, "{guest:?}\n{log}");
            assert!(has_left_all(&log), "{guest:?}\n{log}");
            // Its end goes on without what is late, and so this would pass. That a disk is slow is nobody's fault here.
            let was_late = log.contains("the translation file is late with something");
            let was_slow = log.contains("one read of the translation file took");
            assert!(
                !was_late || was_slow,
                "{guest:?}: late, and the disk wasn't slow\n{log}"
            );
            assert!(
                again <= file.may_come_again(),
                "{again} units again:\n{log}"
            );
            bytes
        };
        let first = run(&mut file, (kernels[0].clone(), 1));
        assert!(
            first > 1 << 20,
            "{first} bytes of units: is it another form?"
        );
        for kernel in &kernels[1..] {
            run(&mut file, (kernel.clone(), 1));
        }
        run(&mut file, (kernels[0].clone(), 4));
    }

    /// The devices come to rest after the vCPUs, so a line may still move when nobody takes that any more. The machine that goes on begins with it.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and ROOTSTOCK_LINUX: cargo xtask vm; not in QEMU: nobody types there while it stands still"]
    fn linux_answers_what_was_typed_while_the_machine_stood_still() {
        let (kernels, initramfs) = linux();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        for guest in each(&kernels[..1], &cpus("1,4")) {
            let machine = || start(&monitor, &guest, &initramfs, " guest.shell");
            let mut shell = None;
            let began = Instant::now();
            let listening = machine().listen(|line, control| {
                if line == "guest: shell" {
                    shell = Some(began.elapsed());
                    control.send(b"exit\r").unwrap();
                }
            });
            let whole = listening.run().unwrap();
            assert!(is_well(&whole), "{}\n{}", whole.log, whole.cpus);
            // Long after that it waits for a line. A host with much else to do may be later still, and what is typed before the
            // shell is there is lost: Linux empties the port as it begins to use it.
            let mut after = 2 * shell.expect("it came to a shell") + Duration::from_millis(500);
            let mut saved = loop {
                let mut first = machine();
                first.suspend = Some(after);
                let first = first.run().unwrap();
                assert!(is_right(&first), "{}", first.log);
                let saved = first.saved.expect("nobody ended the shell");
                if first.console.contains("guest: shell") {
                    break saved;
                }
                after *= 2;
            };
            saved.send(b"echo $((6 * 7))\rexit\r").unwrap();
            let mut second = machine();
            second.from = Some(saved);
            let second = second.run().unwrap();
            println!("{guest:?}: {:?} after {:?}", second.end, second.ran);
            let has_answered = second.console.lines().any(|line| line.trim() == "42");
            assert!(
                is_well(&second) && has_answered,
                "{}\n{}\n{}",
                second.console,
                second.log,
                second.cpus
            );
        }
    }

    /// The monitor has much less memory here than it is given elsewhere, and keeps translations too.
    fn little_memory(first: usize) {
        let (kernels, initramfs) = linux();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let path = new_path(&format!("little-{first}"));
        for guest in quarter(&kernels, first) {
            for start_number in [1, 2] {
                let mut machine = start(&monitor, &guest, &initramfs, "");
                machine.heap = 24 << 20;
                machine.store = Some(path.clone());
                let outcome = machine.run().unwrap();
                println!("{guest:?}, start {start_number}: {:?}", outcome.took);
                let well = outcome.console.contains("guest: all is well");
                let log = format!("{}\n{}", outcome.log, outcome.cpus);
                assert!(is_well(&outcome) && well, "{guest:?}\n{log}");
            }
            std::fs::remove_file(&path).unwrap();
        }
    }

    in_parts! { "needs /dev/kvm, the monitor and ROOTSTOCK_LINUX: cargo xtask vm; not in QEMU: it decides how much memory the monitor has" little_memory:
        linux_runs_with_little_memory_for_the_monitor_1_of_4 0
        linux_runs_with_little_memory_for_the_monitor_2_of_4 1
        linux_runs_with_little_memory_for_the_monitor_3_of_4 2
        linux_runs_with_little_memory_for_the_monitor_4_of_4 3
    }

    /// How often Linux has taken the serial port's interrupt, from that line of `/proc/interrupts`: the interrupt's
    /// number, a count for each vCPU, and names.
    fn taken(line: &str) -> Option<u64> {
        let counts = line.strip_suffix("uart-pl011")?.split_whitespace().skip(1);
        Some(counts.map_while(|count| count.parse::<u64>().ok()).sum())
    }

    /// `examples/linux.rs` with a pipe in place of the terminal: what is typed arrives, a prompt is shown before its line has an end, and
    /// it ends with the machine.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and ROOTSTOCK_LINUX: cargo xtask vm; in QEMU too"]
    fn linux_in_the_example_has_the_terminal_as_its_console() {
        let (kernels, _) = linux();
        let directory = kernels[0].parent().unwrap();
        let example =
            std::env::var_os("ROOTSTOCK_LINUX_EXAMPLE").expect("run this by `cargo xtask vm`");
        let mut child = Command::new(example)
            .args([&kernels[0], &directory.join("initramfs.cpio")])
            .args(["--cpus", "2", "--memory", "512"])
            .args(["--append", "panic=-1 guest.shell"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut keys, mut screen) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let mut shown = Vec::new();
        let mut until = |words: &str| {
            while !shown.ends_with(words.as_bytes()) {
                let mut byte = [0];
                if screen.read(&mut byte).unwrap() == 0 {
                    panic!("no {words:?} in {}", String::from_utf8_lossy(&shown));
                }
                shown.extend(byte);
            }
        };
        until("guest: shell");
        // No line's end: it stands behind the prompt.
        keys.write_all(b"printf '%s: ' $((6 * 7)); read x; echo got-$x\r")
            .unwrap();
        until("42: ");
        keys.write_all(b"it\r").unwrap();
        until("got-it");
        keys.write_all(b"exit\r").unwrap();
        assert!(child.wait().unwrap().success());
    }

    /// Types commands to the shell of the initramfs, and reads the answers. `ROOTSTOCK_LINUX_STARTS` says how
    /// often each kernel starts with each number of vCPUs; what one that fails has said is shown.
    ///
    /// The second answer says how often the serial port's interrupt was taken. Its line is high until the driver has
    /// read what came, so a machine that misses the fall takes it for ever: a handful is right, not thousands.
    ///
    /// The third has what programs go by when they choose their code: dot products are there, and arithmetic in half precision isn't told of.
    #[test]
    #[ignore = "needs /dev/kvm, the monitor and ROOTSTOCK_LINUX: cargo xtask vm; in QEMU too"]
    fn linux_starts_to_a_shell_that_answers() {
        let (kernels, initramfs) = linux();
        let monitor = flat(&file("ROOTSTOCK_MONITOR")).unwrap();
        let starts = number("ROOTSTOCK_LINUX_STARTS", 1);
        let mut failed = 0;
        for guest in each(&kernels, &cpus("1,4")) {
            let name = format!("{}, vCPUs: {}", guest.0.display(), guest.1);
            let mut times = Vec::new();
            for n in 1..=starts {
                let machine = start(&monitor, &guest, &initramfs, " guest.shell");
                let began = Instant::now();
                let (mut asked, mut answered, mut interrupts) = (None, None, None);
                let mut is_told_right = false;
                let listening = machine.listen(|line, control| match line {
                    "guest: shell" => {
                        asked = Some(began.elapsed());
                        let typed = b"echo $((6 * 7))\rgrep pl011 /proc/interrupts\rgrep -m1 Features /proc/cpuinfo\rexit\r";
                        control.send(typed).unwrap();
                    }
                    "42" => answered = Some(began.elapsed()),
                    _ if line.starts_with("Features") => {
                        let has = |feature| line.split_whitespace().any(|word| word == feature);
                        is_told_right = has("asimddp") && !["fphp", "asimdhp", "asimdfhm"].map(has).contains(&true);
                    }
                    _ => interrupts = interrupts.or_else(|| taken(line)),
                });
                let outcome = listening.run().unwrap();
                match answered {
                    Some(time)
                        if is_well(&outcome)
                            && is_told_right
                            && interrupts.is_some_and(|n| n < 1000) =>
                    {
                        println!(
                            "{name}, start {n}: a shell after {asked:.2?}, its answer after {time:.2?}, {interrupts:?} interrupts"
                        );
                        times.push(time);
                        show_counts(&outcome.log);
                    }
                    _ => {
                        failed += 1;
                        println!(
                            "{name}, start {n} FAILED: {:?} after {:?}, {interrupts:?} interrupts\n{}\n{}\n{}",
                            outcome.end, outcome.took, outcome.console, outcome.log, outcome.cpus
                        );
                    }
                }
            }
            times.sort();
            if let (Some(first), Some(last)) = (times.first(), times.last()) {
                let middle = times[times.len() / 2];
                println!(
                    "{name}: {} of {starts} starts, {first:?} to {last:?}, middle {middle:?}",
                    times.len()
                );
            }
        }
        assert_eq!(failed, 0, "starts failed");
    }
}
