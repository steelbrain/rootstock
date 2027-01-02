//! ARM systems under the monitor, in a virtual machine of QEMU's on this arm64 host.
//!
//! `ROOTSTOCK_MONITOR` and `ROOTSTOCK_BARE` name the files of the monitor and of the programs of `bare`, of which
//! `ROOTSTOCK_ONLY` names one if the others are not to run,
//! and `ROOTSTOCK_LINUX` a directory with kernels (`Image-*`) and their `initramfs.cpio`.
#![cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::{Duration, Instant};

    use abi::Span;
    use bare::{LOAD, PROGRAMS, differences};
    use monitor_arm64::{Boot, IMAGE_ALIGN, MAGIC, MEMORY};
    use run_vm::{Linux, Placed};

    /// What the system has, and the monitor behind it.
    const RAM: Span = Span {
        at: MEMORY,
        len: 512 << 20,
    };
    const OWN: u64 = 512 << 20;
    /// QEMU puts a device tree of its own at the start of the memory, which is nobody's.
    const QEMUS: u64 = 2 << 20;

    /// How the lines begin in which the monitor differs on this CPU: a device's register comes
    /// from the host, without its sign: docs/arm64-host/guest.md, section 4.
    const KNOWN: &[&str] = &["ldrsh w5: ", "ldrsh x5: ", "ldrsb w5: ", "ldrsb x5: "];

    /// What these ask for isn't done on this host: docs/arm64-host/guest.md, section 4, "Known differences".
    const FOR_DEBUGGERS: &[&str] = &["steps", "points"];

    /// A branch to an address with a tag goes on without it, as [`KNOWN`]: TBID is newer than ARMv8.0.
    const TBID: (&str, [&str; 4]) = (
        "  tbi 1, tbid 1:",
        ["    br 5a", "    br 80", "    blr a5", "    blr 7f"],
    );

    /// What came of a machine: all that its serial port got, and whether it switched itself off.
    struct Outcome {
        console: String,
        off: bool,
        took: Duration,
    }

    fn file(variable: &str) -> PathBuf {
        let name = format!("{variable} names a file or a directory: see the README");
        std::env::var_os(variable).expect(&name).into()
    }

    /// Runs the machine until it switches itself off, or for `limit`. `as_chip`: with all that the chip has
    /// which gave the answers, PAN, 16 bytes at once and the pace of its counter.
    fn run(cpus: u32, as_chip: bool, system: Placed, limit: Duration) -> Outcome {
        let directory = std::env::temp_dir().join(format!("monitor-arm64-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let boot = Boot {
            magic: MAGIC,
            cpus: cpus.into(),
            ram: RAM.len,
            own: OWN,
            entry: system.entry,
            x0: system.x0,
            gicd: bare::GICD,
            gicr: bare::GICR,
            pan: as_chip.into(),
            counter_hz: if as_chip { 24_000_000 } else { 0 },
            lse2: as_chip.into(),
        };
        let above = RAM.at + RAM.len;
        let mut command = Command::new("qemu-system-aarch64");
        command
            .args(["-M", "virt,gic-version=2", "-accel", "kvm", "-cpu", "host"])
            .args([
                "-no-reboot",
                "-nographic",
                "-nodefaults",
                "-net",
                "none",
                "-serial",
                "stdio",
            ])
            .args(["-smp", &cpus.to_string()])
            .args(["-m", &((RAM.len + OWN) >> 20).to_string()]);
        let mut load = |at: u64, path: &Path| {
            let path = path.display();
            command.arg("-device");
            command.arg(format!("loader,file={path},addr={at:#x},force-raw=on"));
        };
        let pieces = system
            .load
            .into_iter()
            .chain([(above, boot.bytes().to_vec())]);
        for (n, (at, bytes)) in pieces.enumerate() {
            let path = directory.join(n.to_string());
            std::fs::write(&path, bytes).unwrap();
            load(at, &path);
        }
        let image = above + IMAGE_ALIGN;
        load(image, &file("ROOTSTOCK_MONITOR"));
        command.args(["-device", &format!("loader,addr={image:#x},cpu-num=0")]);

        let start = Instant::now();
        let mut qemu = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("qemu-system-aarch64 has to be installed");
        let mut from = qemu.stdout.take().unwrap();
        let (send, receive) = channel();
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(len @ 1..) = from.read(&mut bytes) {
                if send.send(bytes[..len].to_vec()).is_err() {
                    return;
                }
            }
        });
        let mut console = Vec::new();
        let ended = loop {
            let left = limit.saturating_sub(start.elapsed());
            match receive.recv_timeout(left) {
                Ok(bytes) if !left.is_zero() => console.extend(bytes),
                Err(RecvTimeoutError::Disconnected) => break true,
                Ok(_) | Err(RecvTimeoutError::Timeout) => break false,
            }
        };
        if !ended {
            // Fails only where it has ended.
            let _ = qemu.kill();
        }
        let status = qemu.wait().unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        Outcome {
            console: String::from_utf8_lossy(&console).replace('\r', ""),
            off: ended && status.success(),
            took: start.elapsed(),
        }
    }

    /// Without the lines of the monitor's own log.
    fn compared(text: &str) -> String {
        let mut tbid = false;
        text.split_inclusive('\n')
            .filter(|line| {
                if line.starts_with("  tbi ") {
                    tbid = line.starts_with(TBID.0);
                }
                let known = KNOWN.iter().any(|known| line.starts_with(known))
                    || tbid && TBID.1.iter().any(|known| line.starts_with(known));
                !known && !line.starts_with("monitor: ")
            })
            .collect()
    }

    #[test]
    #[ignore = "needs /dev/kvm, QEMU, the monitor and the ARM programs"]
    fn bare_programs_see_what_they_see_on_a_real_chip() {
        let programs = std::fs::read(file("ROOTSTOCK_BARE")).unwrap();
        let mut failed = Vec::new();
        let only = std::env::var("ROOTSTOCK_ONLY").ok();
        for (number, program) in PROGRAMS.iter().enumerate() {
            let is_left_out = FOR_DEBUGGERS.contains(&program.name);
            if only
                .as_ref()
                .map_or(is_left_out, |only| only != program.name)
            {
                continue;
            }
            let system = Placed {
                load: vec![(LOAD, programs.clone())],
                entry: LOAD,
                x0: number as u64,
            };
            // `order` takes 2 seconds where each vCPU has a CPU, and up to 220 with four of them on three.
            let outcome = run(program.cpus, true, system, Duration::from_secs(600));
            println!("{}: {:?}", program.name, outcome.took);
            // How long parts of it took.
            for line in outcome.console.lines().filter(|line| line.starts_with('#')) {
                println!("  {line}");
            }
            let (expected, given) = (compared(program.answer), compared(&outcome.console));
            if let Some(difference) = differences(&expected, &given) {
                println!("{} FAILED:\n{difference}", program.name);
            } else if outcome.off {
                continue;
            }
            println!("{}", outcome.console);
            failed.push(program.name);
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    #[test]
    #[ignore = "needs /dev/kvm, QEMU and the monitor"]
    fn a_kernel_with_more_bits_of_address_than_there_are_is_refused_in_one_sentence() {
        let code = bare::TOO_WIDE.iter().flat_map(|word| word.to_le_bytes());
        let system = Placed {
            load: vec![(LOAD, code.collect())],
            entry: LOAD,
            x0: 0,
        };
        let Outcome { console, off, .. } = run(1, false, system, Duration::from_secs(60));
        assert!(off, "{console}");
        assert_eq!(
            console.lines().last(),
            Some("monitor: this kernel uses 48 bits of address, and Rootstock has 47")
        );
        assert!(!console.contains("crash"), "{console}");
    }

    /// Waits for the line that the first programs of the initramfs end with. `ROOTSTOCK_LINUX_CPUS` says how
    /// many vCPUs, as in `1,4`.
    #[test]
    #[ignore = "needs /dev/kvm, QEMU, the monitor and ROOTSTOCK_LINUX"]
    fn linux_runs_its_tests_and_switches_itself_off() {
        let directory = file("ROOTSTOCK_LINUX");
        let kernels = std::fs::read_dir(&directory).unwrap();
        let mut kernels: Vec<_> = kernels
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("Image-")
            })
            .collect();
        kernels.sort();
        assert!(!kernels.is_empty(), "no kernel in {}", directory.display());
        let cpus = std::env::var("ROOTSTOCK_LINUX_CPUS").unwrap_or_else(|_| "1,4".to_owned());
        let mut failed = Vec::new();
        for kernel in &kernels {
            for cpus in cpus.split(',').map(|n| n.parse().unwrap()) {
                let linux = Linux {
                    kernel: std::fs::read(kernel).unwrap(),
                    initramfs: std::fs::read(directory.join("initramfs.cpio")).unwrap(),
                    command_line: "console=ttyAMA0 earlycon panic=-1".to_owned(),
                    place: 0,
                };
                let ram = Span {
                    at: RAM.at + QEMUS,
                    len: RAM.len - QEMUS,
                };
                let system = linux.place((cpus, abi::CPUS_BY_16), ram).unwrap();
                let outcome = run(cpus, false, system, Duration::from_secs(120));
                let name = format!("{}, vCPUs: {cpus}", kernel.display());
                println!("{name}: off: {}, after {:?}", outcome.off, outcome.took);
                println!("{}", outcome.console);
                if !outcome.off || !outcome.console.contains("guest: all is well") {
                    failed.push(name);
                }
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }
}
