//! `linux KERNEL [INITRAMFS] [--cpus N] [--memory MIB] [--append WORDS] [--store FILE]`: starts an arm64 Linux in a virtual machine
//! on this PC, with its serial port on this terminal. It ends with the machine, or by Ctrl-].
//!
//! KERNEL is a flat `Image`: [the README](../README.md) says which kernels can start and how to get one from what a
//! distribution has. INITRAMFS is a cpio archive, compressed or not, as the kernel can read it. FILE keeps the translated code
//! for the next start. The monitor is the one that `ROOTSTOCK_MONITOR` names, or lies beside this program as in a release, and
//! `cargo run` builds it from this directory.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod on_kvm {
    use std::error::Error;
    use std::io::{IsTerminal, Read, Write};
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitCode};
    use std::sync::mpsc::channel;
    use std::time::Duration;

    use run_vm::{End, Linux, Machine, flat};

    const USAGE: &str =
        "usage: linux KERNEL [INITRAMFS] [--cpus N] [--memory MIB] [--append WORDS] [--store FILE]";
    const MIB: u64 = 1 << 20;
    /// Who has this from a release has none of the source's files.
    const KERNELS: &str = "https://github.com/steelbrain/rootstock/tree/master/crates/run-vm#linux-from-a-distribution";
    /// Ctrl-], as telnet has it. All others are the ARM system's.
    const LEAVE: u8 = 0x1d;

    struct Options {
        files: Vec<PathBuf>,
        cpus: u32,
        memory: u32,
        append: String,
        store: Option<PathBuf>,
    }

    fn options() -> Result<Options, Box<dyn Error>> {
        let mut options = Options {
            files: Vec::new(),
            cpus: 2,
            memory: 1024,
            append: String::new(),
            store: None,
        };
        let mut words = std::env::args().skip(1);
        while let Some(word) = words.next() {
            if !word.starts_with("--") {
                options.files.push(word.into());
                continue;
            }
            let value = words.next().ok_or(USAGE)?;
            let wrong = |error| format!("{word} {value}: {error}");
            match &word[..] {
                "--cpus" => options.cpus = value.parse().map_err(wrong)?,
                "--memory" => options.memory = value.parse().map_err(wrong)?,
                "--append" => options.append = value,
                "--store" => options.store = Some(value.into()),
                _ => return Err(USAGE.into()),
            }
        }
        if matches!(options.files.len(), 1 | 2) {
            Ok(options)
        } else {
            Err(USAGE.into())
        }
    }

    /// Where a release has the monitor, seen from the directory of its programs.
    fn released() -> Option<PathBuf> {
        let file = std::env::current_exe()
            .ok()?
            .parent()?
            .join("../monitor/monitor.bin");
        file.exists().then_some(file)
    }

    /// The monitor's flat file, from the one that the variable names, flat already or as the linker made it, or the one that was released
    /// with this program, or built here as users get it.
    fn monitor() -> Result<Vec<u8>, Box<dyn Error>> {
        let file = match std::env::var_os("ROOTSTOCK_MONITOR")
            .map(PathBuf::from)
            .or_else(released)
        {
            Some(file) => file,
            None => {
                // Cargo says it to what it runs. As a part of this program it would name the directory where a release was built.
                let here = std::env::var_os("CARGO_MANIFEST_DIR")
                    .ok_or("there is no ../monitor/monitor.bin beside this program, and ROOTSTOCK_MONITOR names none")?;
                let root = Path::new(&here).join("../..");
                let target = root.join("target");
                eprintln!("linux: building the monitor");
                let status = Command::new("cargo")
                    .args(["build", "--quiet", "--locked", "--profile=dist"])
                    .args(["--package=monitor", "--target=x86_64-unknown-none"])
                    .env("CARGO_TARGET_DIR", &target)
                    .current_dir(&root)
                    .status()?;
                if !status.success() {
                    return Err("the monitor could not be built".into());
                }
                target.join("x86_64-unknown-none/dist/monitor")
            }
        };
        let file = read(&file)?;
        let is_linked = file.starts_with(b"\x7fELF");
        Ok(if is_linked { flat(&file)? } else { file })
    }

    fn read(path: &Path) -> Result<Vec<u8>, String> {
        std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))
    }

    /// The terminal as it was, for when this goes.
    struct Raw(libc::termios);

    impl Raw {
        /// Every key goes to the ARM system as it is pressed, and nothing is shown but what that writes. `None`: no terminal.
        fn new() -> Option<Raw> {
            let input = std::io::stdin();
            if !input.is_terminal() {
                return None;
            }
            // SAFETY: all zero is a valid value of this structure.
            let mut was: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: it writes there and nowhere else.
            if unsafe { libc::tcgetattr(input.as_raw_fd(), &raw mut was) } != 0 {
                return None;
            }
            let mut raw = was;
            // SAFETY: it changes that structure alone.
            unsafe { libc::cfmakeraw(&raw mut raw) };
            // SAFETY: a whole structure, as the call before gave it.
            unsafe { libc::tcsetattr(input.as_raw_fd(), libc::TCSANOW, &raw const raw) };
            Some(Raw(was))
        }

        fn back(&self) {
            // SAFETY: as the terminal gave it.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw const self.0) };
        }
    }

    pub(super) fn main() -> Result<ExitCode, Box<dyn Error>> {
        let options = options()?;
        let mut machine = Machine::new(monitor()?);
        machine.cpus = options.cpus;
        machine.ram.len = u64::from(options.memory) * MIB;
        // The monitor has 8 bytes for each 4 KiB of the machine's memory.
        let of_pages = (machine.ram.len / 512).next_multiple_of(2 * MIB);
        (machine.heap, machine.cache) = (256 * MIB + of_pages, 256 * MIB);
        machine.store = options.store;
        machine.limit = Duration::MAX;
        let initramfs = options.files.get(1).map(|path| read(path)).transpose()?;
        let machine = machine.boot(Linux {
            kernel: read(&options.files[0])?,
            initramfs: initramfs.unwrap_or_default(),
            command_line: format!("console=ttyAMA0 earlycon {}", options.append),
        });

        let (types, typed) = channel();
        let machine = machine.terminal(typed, |bytes| {
            let mut screen = std::io::stdout().lock();
            // Whoever closed the screen has seen enough, and the machine goes on.
            let _ = screen.write_all(bytes).and_then(|()| screen.flush());
        });
        eprintln!("linux: starting; Ctrl-] ends it at once");
        let raw = Raw::new();
        let was = raw.as_ref().map(|raw| Raw(raw.0));
        // Not waited for at the end, as it waits for a key.
        std::thread::spawn(move || {
            let mut some = [0; 256];
            while let Ok(many @ 1..) = std::io::stdin().read(&mut some) {
                if let Some(raw) = &was
                    && some[..many].contains(&LEAVE)
                {
                    raw.back();
                    eprintln!("\nlinux: ended by Ctrl-]");
                    std::process::exit(130);
                }
                if types.send(some[..many].to_vec()).is_err() {
                    return;
                }
            }
        });
        let outcome = machine.run();
        if let Some(raw) = raw {
            raw.back();
        }
        let outcome = outcome?;
        match outcome.end {
            End::Off => eprintln!("linux: switched off after {:.1?}", outcome.took),
            End::Reset => eprintln!("linux: asked for a restart after {:.1?}", outcome.took),
            End::Refused => {
                let mut why = outcome.log.lines();
                let why = why.rfind(|line| line.starts_with("monitor: this kernel"));
                let why = why.unwrap_or(&outcome.log);
                eprintln!("{why}\nlinux: {KERNELS} says which kernels start");
                return Ok(ExitCode::FAILURE);
            }
            end => {
                eprintln!("{}{}linux: {end:?}", outcome.log, outcome.cpus);
                return Ok(ExitCode::FAILURE);
            }
        }
        Ok(ExitCode::SUCCESS)
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() -> std::process::ExitCode {
    on_kvm::main().unwrap_or_else(|error| {
        eprintln!("linux: {error}");
        std::process::ExitCode::FAILURE
    })
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("this needs Linux on x86-64");
}
