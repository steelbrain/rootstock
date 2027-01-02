//! The same machine in QEMU: its `virt` board, whose memory, serial port and interrupt controller lie where [`Machine`]'s
//! do, under the accelerator that starts the monitor. QEMU is a program that is started, and no more.
//!
//! What [`Machine`] says of the monitor's heap and cache does not hold here, as QEMU has sizes of its own.
use crate::Error;
use crate::calls::End;
use crate::machine::{Control, Devices, Machine, Outcome, Saved, Terminal, Watcher, Wide, lock};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{
    AtomicBool, AtomicU32,
    Ordering::{Relaxed, SeqCst},
};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Before each line of the monitor's log.
const LOG: &str = "rootstock: ";
/// In QEMU's own words, that the monitor asked for the end by its crash call.
const GAVE_UP: &str = "rootstock: the monitor has stopped";
/// That a vCPU didn't come to a stop in two seconds, as the machine was to be suspended.
const TOO_LATE: &str = "the monitor did not tell vCPU";
/// Of a machine whose monitor is still starting, that it can't be suspended yet: as QEMU says it now, and as it did until 29 December 2026.
const TOO_EARLY: [&str; 2] = ["has only just been started", "has not come to a stop"];
const REFUSED: &str = "rootstock: this machine can't run that system";
const RAM: u64 = 1 << 30;
/// QEMU's name for its side of the interrupt controller.
const GIC: &str = "child<rootstock-arm-gicv3>";

/// A new directory, gone at the end.
struct Directory(PathBuf);

impl Directory {
    fn new() -> Result<Directory, Error> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "run-vm-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path).map_err(|e| failed("making a directory", &e))?;
        Ok(Directory(path))
    }

    fn file(&self, name: &str, bytes: &[u8]) -> Result<PathBuf, Error> {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).map_err(|e| failed("writing a file for QEMU", &e))?;
        Ok(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        // What is left behind is in the directory for temporary files.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// QEMU, which does not outlive this.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        // Both fail only where it has ended.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn failed(what: &str, error: &std::io::Error) -> Error {
    Error::new(format!("{what}: {error}"))
}

/// The ways to QEMU's devices, open once QEMU has said the interrupt controller's name.
#[derive(Default)]
pub(crate) struct Wires {
    /// QEMU's interface for tests of its devices, and that name.
    lines: Mutex<Option<(BufReader<UnixStream>, String)>>,
    serial: Mutex<Option<UnixStream>>,
}

impl Wires {
    pub(crate) fn line(&self, spi: usize, up: bool) -> Result<(), Error> {
        let mut to = lock(&self.lines);
        let (stream, gic) = to.as_mut().ok_or_else(not_yet)?;
        let level = u8::from(up);
        let mut ask = || {
            writeln!(
                stream.get_mut(),
                "set_irq_in {gic} unnamed-gpio-in {spi} {level}"
            )?;
            let mut answer = String::new();
            stream.read_line(&mut answer)?;
            Ok(answer)
        };
        let answer = ask().map_err(|e| failed("raising a line in QEMU", &e))?;
        if answer.trim() == "OK" {
            Ok(())
        } else {
            Err(Error::new(format!("QEMU answered {answer:?} to a line")))
        }
    }

    pub(crate) fn send(&self, bytes: &[u8]) -> Result<(), Error> {
        let mut to = lock(&self.serial);
        to.as_mut()
            .ok_or_else(not_yet)?
            .write_all(bytes)
            .map_err(|e| failed("typing into QEMU's serial port", &e))
    }
}

fn not_yet() -> Error {
    Error::new("QEMU has not named its interrupt controller")
}

/// What QEMU does, as its two output streams tell.
enum Event {
    /// A line of QEMU's control protocol.
    Said(String),
    Gone,
}

pub(crate) fn run(machine: Machine, program: &Path) -> Result<Outcome, Error> {
    if machine.ram.at != RAM {
        return Err(Error::new("QEMU's RAM begins at 1 GiB"));
    }
    if machine.cpu_numbers != abi::CPUS_BY_16 {
        return Err(Error::new("QEMU's `virt` numbers its vCPUs by 16"));
    }
    if machine.midr != 0 {
        return Err(Error::new(
            "QEMU's `virt` has the monitor's own number for its CPUs",
        ));
    }
    if machine.look.is_some() {
        return Err(Error::new("in QEMU, its own debugger looks at registers"));
    }
    if machine.looks_only || machine.is_there.is_some() {
        return Err(Error::new(
            "QEMU itself looks at a state, and shows no registers",
        ));
    }
    if machine.from.as_ref().is_some_and(|from| from.own.is_some()) {
        return Err(Error::new("the machine was suspended outside QEMU"));
    }
    if machine.without_sha || machine.without_avx512 || machine.without_pcid {
        return Err(Error::new("QEMU shows all that the host's CPU has"));
    }
    let lacks = machine.without_steal_time || machine.without_deadline || machine.without_hyperv;
    if lacks || !machine.waits_inside {
        return Err(Error::new("QEMU uses all that the host's KVM has"));
    }
    if matches!(machine.wide, Wide::Always | Wide::Second) {
        return Err(Error::new("QEMU has no wide machine"));
    }
    if machine.engine.at != 0 {
        return Err(Error::new("QEMU's `virt` has no AES engine"));
    }
    if machine.behind != 0 || machine.clocks_apart {
        return Err(Error::new("QEMU looks at the host's clock itself"));
    }
    if machine.keeps_out.is_some() || machine.host_sleeps.is_some() {
        return Err(Error::new("nothing holds a machine up in QEMU"));
    }
    let has_own_disk = machine.forgets.is_some() || machine.disk_takes.is_some();
    if has_own_disk
        || machine.small_pages
        || machine.small_own_pages.is_some()
        || !machine.count.is_empty()
    {
        return Err(Error::new(
            "QEMU says nothing of its memory, nor of events of the CPU, and reads its files itself",
        ));
    }
    let directory = Directory::new()?;
    let bind = |name: &str| {
        let path = directory.0.join(name);
        let listener = UnixListener::bind(&path).map_err(|e| failed("binding a socket", &e))?;
        Ok::<_, Error>((listener, path))
    };
    let (lines, lines_at) = bind("lines")?;
    let (serial, serial_at) = bind("serial")?;
    let mut command = Command::new(program);
    command.args(options(&machine, &directory, &lines_at, &serial_at)?);
    let state = directory.0.join("state");
    let plan = Plan {
        limit: machine.limit,
        goes_on: machine.from.is_some(),
        suspend: machine.suspend.map(|after| (after, state.clone())),
    };
    let mut console = Vec::new();
    if let Some(from) = machine.from {
        let from_there = in_file(&directory.file("from", &from.state)?)?;
        command.args(["-incoming", &from_there]);
        console = from.console;
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let child = command.spawn().map_err(|e| failed("starting QEMU", &e))?;
    let mut qemu = Running(child);
    let (Some(mut stdin), Some(stdout), Some(stderr)) = (
        qemu.0.stdin.take(),
        qemu.0.stdout.take(),
        qemu.0.stderr.take(),
    ) else {
        return Err(Error::new("QEMU has no pipes"));
    };

    let wires = Wires::default();
    let text = Mutex::new(Text::default());
    let (mut watcher, mut listener) = (machine.watcher, machine.listener);
    let (typed, mut shows) = machine.terminal.map(|t| (t.typed, t.shows)).unzip();
    let over = AtomicBool::new(false);
    let (tell, events) = channel();
    let (mut asked, mut ran) = (Ok(None), Duration::ZERO);
    std::thread::scope(|scope| {
        let gone = tell.clone();
        scope.spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tell.send(Event::Said(line)).is_err() {
                    break;
                }
            }
            // Nobody listens any more once the end is known.
            let _ = gone.send(Event::Gone);
        });
        let (text, wires, console, over) = (&text, &wires, &mut console, &over);
        scope.spawn(move || read_errors(stderr, text, wires, &mut watcher));
        // Where QEMU does not get as far as its serial port, `opened` just closes.
        let (open, opened) = channel();
        scope.spawn(move || {
            if let Ok(serial) = opened.recv() {
                read_serial(serial, console, wires, &mut listener, |bytes| {
                    if let Some(shows) = &mut shows {
                        shows(bytes);
                    }
                });
            }
        });
        if let Some(typed) = typed {
            scope.spawn(move || Terminal::types(&typed, over, |bytes| wires.send(bytes)));
        }
        let connect = move || {
            let accept = |from: &UnixListener| from.accept().map(|(stream, _)| stream);
            let (lines, serial) = (accept(&lines)?, accept(&serial)?);
            // Its reader waits for it for as long as `connect` is there.
            let _ = open.send(serial.try_clone()?);
            Ok((lines, serial))
        };
        (asked, ran) = control(&events, &mut stdin, connect, wires, started, &plan);
        // One that was switched off or suspended writes its files and ends by itself.
        if matches!(asked, Ok(Some(End::Off | End::Reset | End::Suspended))) {
            while started.elapsed() < plan.limit && matches!(qemu.0.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        // Its pipes and sockets close with it, and so the threads end.
        let _ = qemu.0.kill();
        over.store(true, SeqCst);
    });
    let took = started.elapsed();
    let text = text.into_inner().unwrap_or_else(PoisonError::into_inner);
    if text.own.contains(TOO_LATE) {
        return Err(Error::new(format!("{}\n{}", text.log, text.own)));
    }
    // The monitor may have given up just as it was to be suspended.
    let gave_up = text.own.contains(GAVE_UP);
    let end = asked?.filter(|end| *end != End::Suspended || !gave_up);
    let end = end.unwrap_or_else(|| {
        if gave_up {
            End::Crash
        } else if text.own.contains(REFUSED) {
            End::Refused
        } else {
            End::Broken(text.own.clone())
        }
    });
    let saved = if end == End::Suspended {
        let state = std::fs::read(&state).map_err(|e| failed("reading QEMU's state", &e))?;
        Some(Saved {
            state,
            console: console.clone(),
            own: None,
        })
    } else {
        None
    };
    Ok(Outcome {
        cpus: match end {
            End::Off | End::Reset | End::Suspended => String::new(),
            _ => text.own,
        },
        end,
        saved,
        ran,
        waits: (0, Duration::ZERO),
        log: text.log,
        console: String::from_utf8_lossy(&console).into_owned(),
        took,
        timeline: Vec::new(),
        code: None,
    })
}

/// QEMU's name for a file that a state goes into or comes from.
fn in_file(path: &Path) -> Result<String, Error> {
    let name = path.to_str().filter(|name| !name.contains(['"', '\\']));
    let name = name.ok_or_else(|| Error::new(format!("QEMU can't be told of {path:?}")))?;
    Ok(format!("file:{name}"))
}

fn options(
    machine: &Machine,
    directory: &Directory,
    lines: &Path,
    serial: &Path,
) -> Result<Vec<OsString>, Error> {
    let with = |before: &str, path: &Path, after: &str| {
        let mut option = OsString::from(before);
        option.push(path);
        option.push(after);
        option
    };
    let monitor = directory.file("monitor.bin", &machine.monitor)?;
    let x0 = match machine.linux {
        None => format!(",x-x0={}", machine.arm_x0),
        Some(_) => String::new(),
    };
    let mut set = with("rootstock,monitor=", &monitor, &x0);
    if let Some(store) = &machine.store {
        set.push(with(",store=", store, ""));
        set.push(format!(",store-size={}B", machine.store_len));
    }
    let mut options: Vec<OsString> = [
        "-M",
        "virt",
        // The counter runs as fast as an Apple chip's, not as `virt`'s own.
        "-cpu",
        "max,cntfrq=24000000",
        "-nodefaults",
        // Until `control` has the interrupt lines.
        "-S",
        "-display",
        "none",
        "-action",
        "reboot=shutdown",
        "-qmp",
        "stdio",
        "-qtest-log",
        "none",
    ]
    .map(OsString::from)
    .into();
    options.extend([
        "-accel".into(),
        set,
        "-smp".into(),
        machine.cpus.to_string().into(),
        "-m".into(),
        format!("{}B", machine.ram.len).into(),
        "-serial".into(),
        with("unix:", serial, ""),
        "-qtest".into(),
        with("unix:", lines, ""),
    ]);
    if let Some(linux) = &machine.linux {
        options.extend([
            "-kernel".into(),
            directory.file("kernel", &linux.kernel)?.into(),
            "-append".into(),
            linux.command_line.clone().into(),
        ]);
        if !linux.initramfs.is_empty() {
            options.push("-initrd".into());
            options.push(directory.file("initramfs", &linux.initramfs)?.into());
        }
    } else {
        options.push("-device".into());
        options.push(format!("loader,addr={},cpu-num=0", machine.arm_entry).into());
    }
    let (at, bytes) = &machine.firmware;
    if !bytes.is_empty() {
        // `virt` has its own flash memory from address 0 on.
        let mut flash = vec![0; *at as usize];
        flash.extend(bytes);
        options.extend(["-bios".into(), directory.file("flash", &flash)?.into()]);
    }
    for (n, (at, bytes)) in machine.load.iter().enumerate() {
        let file = directory.file(&format!("load-{n}"), bytes)?;
        options.push("-device".into());
        options.push(with(
            "loader,force-raw=on,file=",
            &file,
            &format!(",addr={at}"),
        ));
    }
    Ok(options)
}

#[derive(Default)]
struct Text {
    log: String,
    /// What QEMU itself says: errors, and the registers of a vCPU that stopped.
    own: String,
}

/// Sorts QEMU's error stream into the monitor's log and its own words, until it closes.
fn read_errors(stream: impl Read, text: &Mutex<Text>, wires: &Wires, watcher: &mut Watcher) {
    let control = Control(Devices::Qemu(wires));
    let mut stream = BufReader::new(stream);
    let mut bytes = Vec::new();
    while let Ok(1..) = stream.read_until(b'\n', &mut bytes) {
        let line = String::from_utf8_lossy(&bytes);
        let line = line.trim_end_matches('\n');
        let (to, line) = match line.strip_prefix(LOG) {
            Some(line) => (true, line),
            None => (false, line),
        };
        {
            let mut text = lock(text);
            let to = if to { &mut text.log } else { &mut text.own };
            to.push_str(line);
            to.push('\n');
        }
        if to {
            watcher(line, &control);
        }
        bytes.clear();
    }
}

/// Collects what the ARM system sends, behind what it sent before it was suspended, until QEMU closes the port. `shows` gets it as it comes,
/// `listener` by whole lines.
fn read_serial(
    mut stream: UnixStream,
    console: &mut Vec<u8>,
    wires: &Wires,
    listener: &mut Watcher,
    mut shows: impl FnMut(&[u8]),
) {
    let control = Control(Devices::Qemu(wires));
    let (mut heard, mut some) = (console.len(), [0; 4096]);
    while let Ok(many @ 1..) = stream.read(&mut some) {
        shows(&some[..many]);
        console.extend(&some[..many]);
        while let Some(len) = console[heard..].iter().position(|&byte| byte == b'\n') {
            let line = String::from_utf8_lossy(&console[heard..heard + len]);
            listener(line.trim_end(), &control);
            heard += len + 1;
        }
    }
}

/// What is to be done with a machine beside having it run.
struct Plan {
    limit: Duration,
    /// It was suspended, and QEMU reads its state first.
    goes_on: bool,
    /// How long after it was let go it is suspended, and the file for its state.
    suspend: Option<(Duration, PathBuf)>,
}

/// Holds our side of the conversation with QEMU up to the machine's end, and says how long that ran. No end: it stopped without a word here,
/// and what it wrote to its error stream says why.
fn control(
    events: &std::sync::mpsc::Receiver<Event>,
    stdin: &mut ChildStdin,
    connect: impl Fn() -> std::io::Result<(UnixStream, UnixStream)>,
    wires: &Wires,
    started: Instant,
    plan: &Plan,
) -> (Result<Option<End>, Error>, Duration) {
    let mut let_go = None;
    let end = talk(events, stdin, connect, wires, started, plan, &mut let_go);
    (end, let_go.map_or(Duration::ZERO, |at| at.elapsed()))
}

fn talk(
    events: &std::sync::mpsc::Receiver<Event>,
    stdin: &mut ChildStdin,
    connect: impl Fn() -> std::io::Result<(UnixStream, UnixStream)>,
    wires: &Wires,
    started: Instant,
    plan: &Plan,
    let_go: &mut Option<Instant>,
) -> Result<Option<End>, Error> {
    // A QEMU that has already ended says so below.
    let mut ask = |what: &str| {
        let _ = writeln!(stdin, "{what}");
    };
    const GO: &str = r#"{"execute": "cont"}"#;
    const IS_THERE: &str = r#"{"execute": "query-status"}"#;
    const IS_WRITTEN: &str = r#"{"execute": "query-migrate"}"#;
    const NAP: Duration = Duration::from_millis(1);
    // The answers come in order and are told apart by what is in them.
    ask(r#"{"execute": "qmp_capabilities"}"#);
    ask(r#"{"execute": "qom-list", "arguments": {"path": "/machine/unattached"}}"#);
    let suspend_at = || Some(Instant::now() + plan.suspend.as_ref()?.0);
    let (mut next, mut is_asked) = (None, false);
    loop {
        let left = plan.limit.saturating_sub(started.elapsed());
        let now = Instant::now();
        let due = next.map_or(left, |next: Instant| next.saturating_duration_since(now));
        let said = match events.recv_timeout(due.min(left)) {
            Ok(Event::Said(said)) => said,
            Ok(Event::Gone) | Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => {
                if started.elapsed() >= plan.limit {
                    return Ok(Some(End::Late));
                }
                if let Some((_, state)) = plan.suspend.as_ref().filter(|_| due < left) {
                    let to = in_file(state)?;
                    ask(r#"{"execute": "stop"}"#);
                    ask(&format!(
                        r#"{{"execute": "migrate", "arguments": {{"uri": "{to}"}}}}"#
                    ));
                    ask(IS_WRITTEN);
                    (next, is_asked) = (None, true);
                }
                continue;
            }
        };
        let is = |status: &str| said.contains(&format!(r#""status": "{status}""#));
        if let Some(gic) = name_of(&said, GIC) {
            // QEMU connected before it answered anything.
            if let Ok((lines, serial)) = connect() {
                let gic = format!("/machine/unattached/{gic}");
                *lock(&wires.lines) = Some((BufReader::new(lines), gic));
                *lock(&wires.serial) = Some(serial);
            }
            if plan.goes_on {
                ask(IS_THERE);
            } else {
                ask(GO);
                (*let_go, next) = (Some(Instant::now()), suspend_at());
            }
        } else if said.contains(r#""event": "SHUTDOWN""#) {
            if said.contains(r#""guest-shutdown""#) {
                return Ok(Some(End::Off));
            }
            if said.contains(r#""guest-reset""#) {
                return Ok(Some(End::Reset));
            }
            return Ok(None);
        } else if said.contains(r#""event": "STOP""#) && !is_asked {
            return Ok(None);
        } else if is("failed") && TOO_EARLY.iter().any(|early| said.contains(early)) {
            // It asked no vCPU, as the monitor is still starting. Of one that it did ask it says more, and `run` looks for that.
            ask(GO);
            (next, is_asked) = (Some(Instant::now() + NAP), false);
        } else if said.contains(r#""error": "#) || is("failed") {
            return Err(Error::new(format!("QEMU answered {said}")));
        } else if is("completed") {
            ask(r#"{"execute": "quit"}"#);
            return Ok(Some(End::Suspended));
        } else if is("paused") && let_go.is_none() {
            ask(GO);
            (*let_go, next) = (Some(Instant::now()), suspend_at());
        } else if said.contains(r#""status": "#) {
            std::thread::sleep(NAP);
            ask(if is_asked { IS_WRITTEN } else { IS_THERE });
        }
    }
}

/// The name of the object of a type, from QEMU's list of `{"name": ..., "type": ...}` in any order.
fn name_of<'a>(list: &'a str, kind: &str) -> Option<&'a str> {
    let entry = list
        .split('}')
        .find(|entry| entry.contains(&format!("\"{kind}\"")))?;
    entry
        .split_once(r#""name": ""#)?
        .1
        .split_once('"')
        .map(|(name, _)| name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_object_is_found_by_its_type_in_either_order() {
        let list = r#"{"return": [{"name": "device[0]", "type": "child<max-arm-cpu>"}, {"type": "child<rootstock-arm-gicv3>", "name": "device[3]"}]}"#;
        assert_eq!(name_of(list, GIC), Some("device[3]"));
        assert_eq!(name_of(list, "child<max-arm-cpu>"), Some("device[0]"));
        assert_eq!(name_of(list, "child<max"), None);
    }
}
