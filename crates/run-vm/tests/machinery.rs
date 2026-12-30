//! The monitor's own machinery on KVM: `cargo xtask vm` builds the monitor and runs these. Most of them run on Windows too: the crate's README.
#![cfg(all(any(target_os = "linux", windows), target_arch = "x86_64"))]
#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use run_vm::Wide;
    use run_vm::{End, Machine, Outcome, flat};
    use std::time::Duration;

    /// `monitor`'s tests answer to this in place of an ARM system's entry.
    const SELFTEST: u64 = u64::MAX;

    fn monitor() -> Vec<u8> {
        let path = std::env::var_os("ROOTSTOCK_MONITOR").expect("run this by `cargo xtask vm`");
        flat(&std::fs::read(path).unwrap()).unwrap()
    }

    fn selftest<'a>(test: u64, cpus: u32) -> Machine<'a> {
        let mut machine = Machine::new(monitor());
        machine.cpus = cpus;
        machine.arm_entry = SELFTEST;
        machine.arm_x0 = test;
        if cpus >= 16 {
            // The usual 64 MiB are barely enough for so many, and a monitor that counts keeps its timeline and its tables there too.
            machine.heap = 80 << 20;
        }
        machine
    }

    /// Where macOS's machines have all their memory. An address below 4 GiB has another place in the machine than one above, and all
    /// other tests have theirs below.
    const ABOVE: u64 = 4 << 30;

    /// Whether the machine is made in QEMU, which has the memory of its `virt` where that board has it, and decides itself how a vCPU waits and
    /// whether the monitor has one of its own.
    fn is_in_qemu() -> bool {
        std::env::var_os("ROOTSTOCK_QEMU").is_some()
    }

    fn ends(outcome: &Outcome, end: &End) {
        assert_eq!(&outcome.end, end, "{}\n{}", outcome.log, outcome.cpus);
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn vcpus_say_hello_take_faults_and_interrupts_and_end() {
        say_hello([1, 2, 4], |_| ());
    }

    /// On Windows the timer is such a one with AMD's CPUs, and nothing here can choose.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: it uses the timer that KVM has"]
    fn vcpus_whose_timers_only_count_down_say_hello_and_take_interrupts_too() {
        say_hello([1, 4], |machine| machine.without_deadline = true);
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn many_vcpus_say_hello_take_faults_and_interrupts_and_end() {
        say_hello([16], |_| ());
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn more_vcpus_than_most_hosts_have_say_hello_take_faults_and_interrupts_and_end() {
        say_hello([20], |_| ());
    }

    fn say_hello<const N: usize>(counts: [u32; N], change: fn(&mut Machine)) {
        for cpus in counts {
            let mut lines = vec![];
            let mut machine = selftest(1, cpus);
            change(&mut machine);
            if cpus == 4 {
                // Half of it is more than the large pieces of single frames have addresses for at first.
                machine.heap = 256 << 20;
            }
            let outcome = machine
                .watch(|line, control| {
                    lines.push(line.to_owned());
                    if line == "raise line 70" {
                        control.line(70, true).unwrap();
                    }
                })
                .run()
                .unwrap();
            ends(&outcome, &End::Off);
            for n in 0..cpus {
                assert!(lines.contains(&format!("hello from vCPU {n}")), "{lines:?}");
            }
            assert!(lines.contains(&"line 70 is up".to_owned()), "{lines:?}");
            assert_eq!(lines.last().unwrap(), "all well");
            for what in ["in spare work", "in a nap for another", "in something else"] {
                let told = |line: &String| {
                    line.starts_with("monitor: vCPU 0 heard nothing for ") && line.contains(what)
                };
                assert!(lines.iter().any(told), "{what}: {lines:?}");
                let all = |line: &String| {
                    let when = [
                        " times over 20 ms ",
                        "; the longest ",
                        " ms on vCPU ",
                        ", until ",
                    ];
                    line.contains(what) && when.iter().all(|part| line.contains(part))
                };
                assert!(lines.iter().any(all), "{what}: {lines:?}");
            }
            // One is timed, and the timer's interrupt told of the other.
            let told = lines.iter().filter(|line| {
                line.starts_with("monitor: vCPU 0 heard nothing for ")
                    && line.contains(" in spare work, until ")
            });
            assert!(told.count() >= 2, "{lines:?}");
            let slept_on = |line: &&String| line.starts_with("monitor: vCPU 0 rested for ");
            let told: Vec<_> = lines.iter().filter(slept_on).collect();
            assert!(
                matches!(told[..], [one] if one.contains("the timer is set no more") && one.ends_with("an ARM interrupt waits: true")),
                "{lines:?}"
            );
            let held = lines
                .iter()
                .position(|line| line == "a lock was held on purpose");
            assert_eq!(held.is_some(), cpus > 1, "{lines:?}");
            if let Some(held) = held {
                says_who_waited(&lines[held + 1]);
            }
            println!("{cpus} vCPUs: {:?}\n{}", outcome.took, outcome.log);
        }
    }

    /// The line that a minute has of waits for the monitor's own locks, after one that a self-test held for more than 5 ms.
    fn says_who_waited(line: &str) {
        let behind = |mark: &str| line.split_once(mark).unwrap_or_else(|| panic!("{line}")).1;
        let number = |text: &str| -> u64 {
            let end = text.find(|c: char| !c.is_ascii_digit()).unwrap();
            text[..end].parse().unwrap()
        };
        assert!(number(behind("own locks for ")) >= 5, "{line}");
        assert!(number(behind("in all, ")) >= 5000, "{line}");
        assert!(number(behind("one waited to was ")) >= 5000, "{line}");
        assert!(
            behind(" at the longest, for ").contains("selftest.rs:"),
            "{line}"
        );
        for until in line.split("until ").skip(2) {
            #[cfg(target_os = "linux")]
            if is_told_the_time() {
                // As the log's own lines have it, and so of today.
                let day = std::time::SystemTime::UNIX_EPOCH
                    .elapsed()
                    .unwrap()
                    .as_secs()
                    / 86400;
                let year = 1970 + day * 400 / 146_097;
                assert!(until.starts_with(&format!("{year}-")), "{line}");
                assert!(until[..24].ends_with('Z'), "{line}");
                continue;
            }
            assert!(until.contains(" ms after the start"), "{line}");
        }
    }

    /// Whether KVM tells its guests the time of day: only where the host's own clock is the CPU's counter.
    #[cfg(target_os = "linux")]
    fn is_told_the_time() -> bool {
        let at = "/sys/devices/system/clocksource/clocksource0/current_clocksource";
        std::fs::read_to_string(at).unwrap().trim() == "tsc"
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn the_cpu_waits_for_work_inside_the_machine_or_not_at_all() {
        let flags = std::fs::read_to_string("/proc/cpuinfo").unwrap();
        let has = |flag: &str| flags.split_whitespace().any(|word| word == flag);
        for inside in [true, false] {
            if !inside && is_in_qemu() {
                continue;
            }
            let mut machine = selftest(1, 2);
            machine.waits_inside = inside;
            let outcome = machine
                .watch(|line, control| {
                    if line == "raise line 70" {
                        control.line(70, true).unwrap();
                    }
                })
                .run()
                .unwrap();
            ends(&outcome, &End::Off);
            let by = if has("waitpkg") {
                "umwait"
            } else if has("mwaitx") && inside {
                "mwaitx"
            } else {
                "a loop"
            };
            let line = format!("waits by {by}\n");
            assert!(outcome.log.contains(&line), "{line}{}", outcome.log);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn the_cpu_sends_no_interrupt_by_itself() {
        let is_on = |file| std::fs::read(file).is_ok_and(|is| matches!(is[..], [b'Y' | b'1', ..]));
        let may = is_on("/sys/module/kvm_amd/parameters/avic")
            || is_on("/sys/module/kvm_intel/parameters/enable_ipiv");
        let outcome = selftest(2, 1).run().unwrap();
        ends(&outcome, &End::Crash);
        // QEMU says it in other words.
        let log = outcome.log + &outcome.cpus;
        assert_eq!(log.contains("switched off for this machine"), may, "{log}");
        assert!(!log.contains("refused to switch it off"), "{log}");
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn a_stack_that_runs_over_ends_the_machine_with_a_message() {
        let outcome = selftest(2, 1).run().unwrap();
        ends(&outcome, &End::Crash);
        assert!(
            outcome.log.contains("exception 14 in the monitor"),
            "{}",
            outcome.log
        );
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn a_fault_while_a_fault_is_handled_is_named() {
        let outcome = selftest(3, 1).run().unwrap();
        ends(&outcome, &End::Crash);
        assert!(
            outcome.log.contains("exception 13 while handling another"),
            "{}",
            outcome.log
        );
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn an_interrupt_in_the_handler_of_another_ends_the_machine_with_a_message() {
        let outcome = selftest(15, 1).run().unwrap();
        ends(&outcome, &End::Crash);
        assert!(
            outcome
                .log
                .contains("exception 227 in the handler of an interrupt"),
            "{}",
            outcome.log
        );
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn the_first_crash_is_told_whole_when_all_vcpus_crash_at_once() {
        for _ in 0..20 {
            let outcome = selftest(5, 4).run().unwrap();
            ends(&outcome, &End::Crash);
            assert_eq!(outcome.log.matches("crash on cpu").count(), 1);
            assert!(
                outcome.log.ends_with("to the last word\n"),
                "{}",
                outcome.log
            );
        }
    }

    /// A batch of units is some 900 KiB, and once the heap is in pieces its frames lie apart. One that lay in more than 64 places was left out, and
    /// nobody said so: the next start made those units once more.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn what_lies_in_many_places_of_memory_is_whole_in_the_translation_file() {
        let words = in_places(19);
        let mut words = (0_u64..).zip(&words);
        assert!(words.all(|(number, word)| *word == number.to_le_bytes()));
    }

    /// A batch starts with a head that says what follows. The place of one that a suspended machine had given the VMM only in part had that head and
    /// zeros behind it: each start read it for nothing, and no other batch ever went there.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn what_a_machine_that_ends_has_not_given_whole_has_no_first_bytes_in_the_translation_file() {
        let words = in_places(20);
        let (first, rest) = words.split_at(4096 / 8);
        assert!(first.iter().all(|word| *word == [0; 8]));
        let there = (4096 / 8..).zip(rest);
        let there = there.filter(|(number, word)| **word == u64::to_le_bytes(*number));
        let there = there.count();
        assert!(there > 0 && there < rest.len(), "{there} of {}", rest.len());
    }

    /// The words that a self-test has written to a translation file from places all over the memory.
    #[cfg(target_os = "linux")]
    fn in_places(test: u64) -> Vec<[u8; 8]> {
        let path = std::env::temp_dir().join(format!("in-places-{test}-{}", std::process::id()));
        let mut machine = selftest(test, 1);
        machine.store = Some(path.clone());
        machine.store_len = 64 << 20;
        let outcome = machine.run().unwrap();
        let file = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        ends(&outcome, &End::Off);
        file.as_chunks::<8>().0[..100 << 10].to_vec()
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn a_vcpu_of_the_monitors_own_works_beside_busy_ones_and_crashes_with_a_message() {
        for cpus in [1, 4] {
            let outcome = selftest(17, cpus).run().unwrap();
            if outcome.log.contains("no vCPU for it") {
                println!("this process has no thread for it beside {cpus}");
                continue;
            }
            ends(&outcome, &End::Crash);
            let crash = format!("crash on cpu {cpus}: in the middle of the work\n");
            assert!(outcome.log.ends_with(&crash), "{}", outcome.log);
            // It let nothing in for long, which is no loss.
            let has = |text: &str| outcome.log.contains(text);
            assert!(has("the longest that a vCPU heard nothing"));
            let line = format!("vCPU {cpus} heard nothing for ");
            let deaf = has(&line) || has(" times over 20 ms in spare work");
            assert!(!deaf, "{}", outcome.log);
            if is_in_qemu() {
                continue;
            }
            // Without one the machine is what it was.
            let mut machine = selftest(17, cpus);
            machine.own_cpu = false;
            let outcome = machine.run().unwrap();
            ends(&outcome, &End::Off);
            assert!(outcome.log.contains("no vCPU for it"), "{}", outcome.log);
        }
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn each_ring_reaches_its_own_part_of_a_vcpu_and_no_more() {
        for cpus in [1, 2, 4, 16] {
            ends(&selftest(6, cpus).run().unwrap(), &End::Off);
        }
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn code_of_both_rings_is_entered_and_left_with_exact_state() {
        for cpus in [1, 2, 4, 16] {
            let machine = selftest(7, cpus);
            let outcome = machine.run().unwrap();
            ends(&outcome, &End::Off);
            println!("{cpus} vCPUs: {:?}\n{}", outcome.took, outcome.log);
        }
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn small_arm_programs_run_and_see_code_changed_under_them() {
        for cpus in [1, 2, 4, 16] {
            let mut machine = selftest(9, cpus);
            if [2, 16].contains(&cpus) && !is_in_qemu() {
                machine.ram.at = ABOVE;
            }
            let outcome = machine.run().unwrap();
            ends(&outcome, &End::Off);
            assert_eq!(outcome.console, "by hand\n");
            println!("{cpus} vCPUs: {:?}\n{}", outcome.took, outcome.log);
        }
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn arm_page_tables_say_what_programs_reach_while_others_change_them() {
        for cpus in [1, 2, 4, 16] {
            let mut machine = selftest(10, cpus);
            if [2, 16].contains(&cpus) && !is_in_qemu() {
                machine.ram.at = ABOVE;
            }
            machine.ram.len = 512 << 20;
            let outcome = machine.run().unwrap();
            ends(&outcome, &End::Off);
            println!("{cpus} vCPUs: {:?}\n{}", outcome.took, outcome.log);
        }
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn old_code_ends_at_a_dsb_even_on_vcpus_that_have_no_cpu() {
        let each_has_one = [(2, false), (4, false)].into_iter();
        // The platform on Windows doesn't say that a vCPU has none.
        let shares = [(2, true), (3, true)].into_iter();
        for (cpus, share_one) in each_has_one.chain(shares.filter(|_| cfg!(target_os = "linux"))) {
            #[cfg(target_os = "linux")]
            if share_one {
                stay_here();
            }
            let mut machine = selftest(16, cpus);
            machine.ram.len = 512 << 20;
            let outcome = machine.run().unwrap();
            ends(&outcome, &End::Off);
            println!("{cpus} vCPUs: {:?}\n{}", outcome.took, outcome.log);
            let none = outcome.log.contains("\n0 times a DSB left");
            assert!(!share_one || !none, "each vCPU had a CPU at all DSBs");
        }
    }

    /// This thread, and those that it starts from now on, stay on the CPU that it is on.
    #[cfg(target_os = "linux")]
    fn stay_here() {
        // SAFETY: asks for the CPU that this thread runs on.
        let cpu = unsafe { libc::sched_getcpu() };
        // SAFETY: a set of CPUs is bits, for which 0 is a value.
        let mut one: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        // SAFETY: the kernel's own number of a CPU is one that the set has room for.
        unsafe { libc::CPU_SET(cpu.try_into().unwrap(), &mut one) };
        // SAFETY: the set is read for its size.
        let kept = unsafe { libc::sched_setaffinity(0, size_of_val(&one), &raw const one) };
        assert_eq!(kept, 0, "{}", std::io::Error::last_os_error());
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn an_arm_system_starts_where_it_is_loaded_and_switches_itself_off() {
        // add x0, x0, #8; hvc #0: SYSTEM_OFF, if X0 is what the machine was given. Then a word that
        // is no instruction: no vector is set, so what follows never ends, and the log says so.
        let words = [0x9100_2000u32, 0xd400_0002, 0];
        let program: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        for (x0, end, most) in [(0x8400_0000, End::Off, 100), (5, End::Late, 5)] {
            let mut machine = Machine::new(monitor());
            machine.cpus = 2;
            // QEMU has a device tree at the start of the memory.
            machine.arm_entry = machine.ram.at + (2 << 20);
            machine.load.push((machine.arm_entry, program.clone()));
            machine.arm_x0 = x0;
            // Until the second one has said what it has to, which takes a busy host longer.
            machine.limit = Duration::from_secs(most);
            let outcome = machine.run().unwrap();
            ends(&outcome, &end);
            let told = outcome
                .log
                .contains("the exception vector 0x200 cannot be fetched");
            assert_eq!(told, end == End::Late, "{}", outcome.log);
        }
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn firmware_runs_in_memory_of_its_own() {
        let words = [
            0x5800_00c0u32, // ldr x0, 6f
            0xd2a8_0401,    // mov x1, #0x40200000, in the RAM
            0xf900_0020,    // str x0, [x1]
            0xf940_0020,    // ldr x0, [x1]
            0xd400_0002,    // hvc #0
            0xd503_201f,    // nop
            0x8400_0008,    // 6: SYSTEM_OFF
            0,
        ];
        let mut machine = Machine::new(monitor());
        // Its last page is beyond the last 2 MiB that could be mapped at once.
        machine.firmware = (1 << 20, vec![0; (1 << 20) + 0x5000]);
        machine.arm_entry = (2 << 20) + 0x4000;
        let program: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        machine.firmware.1[(1 << 20) + 0x4000..][..program.len()].copy_from_slice(&program);
        ends(&machine.run().unwrap(), &End::Off);
    }

    /// The first vCPU counts in a loop, the second one sleeps, and nobody switches the third one on.
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: its own debugger looks at registers"]
    fn a_debugger_sees_the_registers_of_vcpus_that_run_sleep_and_are_off() {
        let words = [
            0xd2b0_8000u32, // movz x0, #0x8400, lsl #16
            0xf280_0060,    // movk x0, #3: CPU_ON
            0xd280_0021,    // mov x1, #1
            0x1000_01a2,    // adr x2, 16f
            0xd280_0ee3,    // mov x3, #0x77
            0xd400_0002,    // hvc #0
            0xd2a0_0604,    // mov x4, #0x300000
            0xd518_1044,    // msr cpacr_el1, x4
            0xd503_3fdf,    // isb
            0xd28a_aa05,    // mov x5, #0x5550
            0x9100_00bf,    // mov sp, x5
            0xd51b_d045,    // msr tpidr_el0, x5
            0x1e6e_1003,    // fmov d3, #1.0
            0xeb05_00a7,    // subs x7, x5, x5
            0x9100_04c6,    // 14: add x6, x6, #1
            0x54ff_ffe0,    // b.eq 14b, which reads the flags, so they are kept
            0xd280_0cc5,    // 16: mov x5, #0x66
            0xd503_207f,    // wfi
            0x17ff_ffff,    // b to the wfi
        ];
        let mut machine = Machine::new(monitor());
        machine.cpus = 3;
        let entry = machine.ram.at + 0x8000;
        machine.arm_entry = entry;
        let program = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        machine.load.push((entry, program));
        machine.limit = Duration::from_secs(3);
        let mut counts = vec![];
        let outcome = machine
            .look(Duration::from_millis(2), |vcpus| {
                let [runs, sleeps, off] = vcpus else { panic!() };
                let nothing = abi::Registers {
                    parked: off.parked,
                    ..abi::Registers::default()
                };
                assert_eq!(off, &nothing);
                // The first looks may come before they are where they stay.
                if runs.x[6] == 0 || sleeps.x[5] == 0 {
                    return;
                }
                counts.push(runs.x[6]);
                assert_eq!((runs.on, runs.x[4], runs.cpacr), (1, 0x30_0000, 0x30_0000));
                assert_eq!((runs.sp_el1, runs.tpidr_el0), (0x5550, 0x5550));
                assert_eq!(runs.v[3], [1f64.to_bits(), 0]);
                assert!((entry + 56..=entry + 60).contains(&runs.pc), "{runs:x?}");
                // Z and C, all masked, EL1 on its own stack pointer.
                assert_eq!(runs.pstate, 0x6000_03c5);
                assert_eq!((sleeps.on, sleeps.x[0], sleeps.x[5]), (1, 0x77, 0x66));
                assert!(
                    (entry + 68..=entry + 72).contains(&sleeps.pc),
                    "{sleeps:x?}"
                );
            })
            .run()
            .unwrap();
        ends(&outcome, &End::Late);
        assert!(counts.len() > 100, "{} looks", counts.len());
        // On a busy host, two looks may come before it has run at all.
        assert!(counts.is_sorted(), "{counts:?}");
        counts.dedup();
        assert!(counts.len() > 10, "it goes on behind a look");
        println!("{} looks", counts.len());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn the_log_begins_with_the_monitors_version_and_the_cpu() {
        let outcome = selftest(6, 1).run().unwrap();
        ends(&outcome, &End::Off);
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap();
        let maker = cpuinfo
            .lines()
            .find_map(|line| line.strip_prefix("vendor_id")?.split_once(": "))
            .unwrap()
            .1;
        let signature = std::arch::x86_64::__cpuid(1).eax;
        let begins =
            format!("monitor: version unreleased, on a CPU {maker} {signature:x}, leaf 1 ");
        assert!(outcome.log.starts_with(&begins), "{}", outcome.log);
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn a_wild_pointer_of_the_arm_kernel_ends_the_machine_with_a_message() {
        let outcome = selftest(8, 1).run().unwrap();
        ends(&outcome, &End::Crash);
        assert!(
            outcome.log.contains("EL1 went to the monitor's memory"),
            "{}",
            outcome.log
        );
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; not in QEMU: newer ones have a wide machine for such a kernel"]
    fn a_kernel_with_more_bits_of_address_than_there_are_is_refused_in_one_sentence() {
        let mut machine = Machine::new(monitor());
        // On Windows none is wide.
        #[cfg(target_os = "linux")]
        {
            machine.wide = Wide::Never;
        }
        let code = bare::TOO_WIDE.iter().flat_map(|word| word.to_le_bytes());
        machine.load.push((machine.arm_entry, code.collect()));
        let outcome = machine.run().unwrap();
        ends(&outcome, &End::Refused);
        // The monitor's own vCPU may write a line behind it.
        let says = "monitor: this kernel uses 48 bits of address, and Rootstock has 47";
        let mut lines = outcome.log.lines();
        assert!(lines.any(|line| line == says), "{}", outcome.log);
        assert!(!outcome.log.contains("crash"), "{}", outcome.log);
    }

    #[test]
    #[ignore = "needs /dev/kvm and the monitor: cargo xtask vm; in QEMU too"]
    fn a_machine_that_never_ends_is_stopped() {
        let mut machine = selftest(4, 2);
        machine.limit = Duration::from_millis(300);
        let outcome = machine.run().unwrap();
        ends(&outcome, &End::Late);
        // Ten times that on a host that is full, and then some.
        assert!(outcome.took < Duration::from_secs(6));
    }
}
