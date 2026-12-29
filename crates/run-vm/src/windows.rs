//! The machine on Windows: as much of `machine.rs`, by the same names, as the monitor's own tests and the ARM programs of `bare` ask for.
//! There is no translation file, no suspended machine, no Linux, and nothing is counted.
use crate::Error;
use crate::calls::{Asked, End, Log, move_line};
use crate::mov::Mov;
use crate::places::{SERIAL, SERIAL_LEN, SERIAL_SPI};
use crate::serial::Serial;
use crate::start::{self, LOW_BASE, MIB, PAGE, SHARED};
use crate::whp::{self, CR2, CR3, Exit, Partition, RIP};
use abi::{Boot, Registers, Shared, Span};
use std::any::Any;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::ptr::{NonNull, null_mut};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

type Watcher<'a> = Box<dyn FnMut(&str, &Control) + Send + 'a>;
type Look<'a> = Box<dyn FnMut(&[Registers]) + 'a>;
/// All vCPUs have stopped for a look by then, or never will.
const PARKING: Duration = Duration::from_secs(2);
/// Whatever has run for so long hangs.
const HANGS: Duration = Duration::from_secs(300);

/// What to run. [`Machine::new`] has a default for all but the monitor.
pub struct Machine<'a> {
    pub cpus: u32,
    /// How the ARM system numbers them, as `Boot` has it.
    pub cpu_numbers: u32,
    /// The monitor gets a vCPU of its own beside those, of which the ARM machine isn't told, if this process may use a hardware thread
    /// more than they are.
    pub own_cpu: bool,
    /// Bytes for the monitor's heap and for translated code; multiples of 2 MiB.
    pub heap: u64,
    pub cache: u64,
    /// The ARM system's memory, in ARM physical addresses.
    pub ram: Span,
    /// Memory of the firmware's own, apart from that: where it is, and what is in it at the start.
    pub firmware: (u64, Vec<u8>),
    /// What is in the RAM at the start: an ARM physical address and the bytes there.
    pub load: Vec<(u64, Vec<u8>)>,
    pub arm_entry: u64,
    pub arm_x0: u64,
    /// The machine is stopped after this long, however it is doing.
    pub limit: Duration,
    monitor: Vec<u8>,
    watcher: Watcher<'a>,
    listener: Watcher<'a>,
    look: Option<(Duration, Look<'a>)>,
}

/// All that a run left.
#[derive(Debug)]
pub struct Outcome {
    pub end: End,
    /// The monitor's log.
    pub log: String,
    /// What the ARM system wrote to its serial port.
    pub console: String,
    /// Every vCPU's place, for how long it had a CPU, and what the serial port holds, where the end was neither off nor a reset.
    pub cpus: String,
    pub took: Duration,
    /// How much of that was behind the monitor's own start.
    pub ran: Duration,
}

/// What a watcher can do to the running machine.
pub struct Control<'a> {
    vm: &'a Partition,
    shared: &'a Shared,
    serial: &'a Mutex<Serial>,
}

impl Control<'_> {
    /// Sets the level of a shared peripheral interrupt, 0 being the ARM system's interrupt 32.
    ///
    /// # Errors
    /// The platform refused the interrupt.
    pub fn line(&self, spi: usize, up: bool) -> Result<(), Error> {
        self.vm
            .interrupt(move_line(self.shared, spi, up), abi::VECTOR)
    }

    /// Types something into the serial port.
    ///
    /// # Errors
    /// The platform refused the interrupt that tells the ARM system.
    pub fn send(&self, bytes: &[u8]) -> Result<(), Error> {
        self.serial(|serial| serial.typed(bytes))
    }

    /// Does something with the serial port, and moves its interrupt line if that changed.
    fn serial<T>(&self, what: impl FnOnce(&mut Serial) -> T) -> Result<T, Error> {
        // Held until the line has moved, so that its changes arrive in their order.
        let mut serial = lock(self.serial);
        let before = serial.line();
        let answer = what(&mut serial);
        if serial.line() != before {
            self.line(SERIAL_SPI as usize, serial.line())?;
        }
        Ok(answer)
    }
}

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    fn VirtualAlloc(at: *mut c_void, len: usize, kind: u32, access: u32) -> *mut c_void;
    fn VirtualFree(at: *mut c_void, len: usize, kind: u32) -> i32;
}

/// Memory for the machine, zeroed, and given back at the end.
struct Memory {
    host: NonNull<u8>,
    len: usize,
    /// What Windows gave, a little before that.
    whole: *mut c_void,
}
// SAFETY: it is plain memory, and every shared use of it goes through atomics or raw copies.
unsafe impl Send for Memory {}
// SAFETY: as above.
unsafe impl Sync for Memory {}

impl Memory {
    fn new(len: u64) -> Result<Memory, Error> {
        const RESERVE_AND_COMMIT: u32 = 0x3000;
        const READ_WRITE: u32 = 4;
        let len = len as usize;
        // So that it can be mapped by large pages.
        const LARGE: usize = 2 * MIB as usize;
        // SAFETY: new memory at an address of the system's choice.
        let whole =
            unsafe { VirtualAlloc(null_mut(), len + LARGE, RESERVE_AND_COMMIT, READ_WRITE) };
        let from = whole.cast::<u8>();
        // A null pointer stays one.
        let host = from.wrapping_add(from.align_offset(LARGE));
        let host = NonNull::new(host).filter(|_| !whole.is_null());
        let error = std::io::Error::last_os_error();
        let host = host.ok_or_else(|| Error::new(format!("{len} bytes of memory: {error}")))?;
        Ok(Memory { host, len, whole })
    }

    /// Where so many bytes at `at` are, if all of them are inside.
    fn place(&self, at: u64, len: usize) -> Option<NonNull<u8>> {
        let at = usize::try_from(at).ok()?;
        let end = at.checked_add(len).filter(|end| *end <= self.len);
        // SAFETY: `at` is inside the memory.
        end.map(|_| unsafe { self.host.add(at) })
    }

    fn put(&self, at: u64, bytes: &[u8]) -> Result<(), Error> {
        let to = self.place(at, bytes.len());
        let to =
            to.ok_or_else(|| Error::new(format!("{} bytes don't fit at {at:#x}", bytes.len())))?;
        // SAFETY: the range is inside the memory, and `bytes` is not part of it.
        unsafe { to.copy_from_nonoverlapping(NonNull::from(bytes).cast(), bytes.len()) };
        Ok(())
    }

    fn shared(&self) -> &Shared {
        // SAFETY: the page is inside the monitor's memory, which is longer than this.
        let at = unsafe { self.host.add(SHARED as usize) };
        // SAFETY: aligned, zeroed, and made of atomics and cells alone.
        unsafe { at.cast::<Shared>().as_ref() }
    }

    /// What the monitor says of a vCPU.
    fn registers(&self, vcpu: u32) -> Option<Registers> {
        let shared = self.shared();
        let first = shared.registers_at.load(SeqCst);
        let at = first + u64::from(vcpu) * shared.registers_size.load(SeqCst);
        if first == 0 || !at.is_multiple_of(8) {
            return None;
        }
        let from = self.place(at, size_of::<Registers>())?;
        // SAFETY: aligned and inside; any bytes are numbers, and the vCPU whose they are has stopped.
        Some(unsafe { from.cast().read() })
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        const RELEASE: u32 = 0x8000;
        // SAFETY: it is ours, and nothing refers to it any more.
        unsafe { VirtualFree(self.whole, 0, RELEASE) };
    }
}

/// What the vCPUs' threads share.
struct Common<'a> {
    // Gone before the memory that is in it.
    vm: Partition,
    /// The ARM machine's vCPUs. One of the monitor's own has this number.
    arm_cpus: u32,
    low: Memory,
    /// Set at the end; every vCPU then leaves.
    stop: AtomicBool,
    serial: Mutex<Serial>,
    text: Mutex<Text<'a>>,
    end: Mutex<Option<End>>,
    ended: Condvar,
    /// Since when the monitor is, for the first ARM instruction.
    ready: OnceLock<Instant>,
    /// The number of the last park, and how many vCPUs have stopped for it.
    parked: Mutex<(u32, u32)>,
}

struct Text<'a> {
    /// The watcher has seen each line that it gave out.
    log: Log,
    console: Vec<u8>,
    /// How much of `console` the listener has heard.
    heard: usize,
    cpus: BTreeMap<u32, String>,
    watcher: Watcher<'a>,
    listener: Watcher<'a>,
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Common<'_> {
    /// Waits for the machine's end, or until something else is so.
    fn wait(&self, limit: Duration, enough: impl Fn() -> bool) -> Option<End> {
        let end = lock(&self.end);
        let waited = self
            .ended
            .wait_timeout_while(end, limit, |end| end.is_none() && !enough());
        waited.unwrap_or_else(PoisonError::into_inner).0.clone()
    }

    fn end(&self, how: End) {
        lock(&self.end).get_or_insert(how);
        self.ended.notify_all();
    }

    /// Something that [`Common::wait`] may wait for.
    fn changed(&self) {
        drop(lock(&self.end));
        self.ended.notify_all();
    }

    fn control(&self) -> Control<'_> {
        Control {
            vm: &self.vm,
            shared: self.low.shared(),
            serial: &self.serial,
        }
    }

    /// Has all vCPUs stop, and shows `look` the registers of the ARM machine's. Gives its panic, if there was one.
    fn look(&self, cpus: u32, look: &mut Look) -> Option<Box<dyn Any + Send>> {
        let shared = self.low.shared();
        if shared.registers_at.load(SeqCst) == 0 {
            return None;
        }
        let number = {
            let mut parked = lock(&self.parked);
            *parked = (parked.0 + 1, 0);
            parked.0
        };
        shared.park.store(number, SeqCst);
        for cpu in 0..cpus {
            if let Err(e) = self.vm.interrupt(cpu, abi::VECTOR) {
                self.end(End::Broken(e.to_string()));
                return None;
            }
        }
        let parked = || lock(&self.parked).1;
        if self.wait(PARKING, || parked() == cpus).is_some() {
            return None;
        }
        let all: Option<Vec<_>> = (0..cpus).map(|cpu| self.low.registers(cpu)).collect();
        let whole = all.filter(|all| all.iter().all(|registers| registers.parked == number));
        let Some(mut all) = whole.filter(|_| parked() == cpus) else {
            let parked = parked();
            self.end(End::Broken(format!(
                "{parked} of {cpus} vCPUs stopped for park {number}"
            )));
            return None;
        };
        all.truncate(self.arm_cpus as usize);
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| look(&all))) {
            // The other threads end first, or nobody ever hears of it.
            self.end(End::Broken("a look at the registers panicked".to_owned()));
            return Some(panic);
        }
        // Nobody waits until they have gone on: the next park has another number.
        shared.park.store(0, SeqCst);
        None
    }

    /// A byte from the serial port. The listener hears of each whole line.
    fn sent(&self, byte: u8) {
        let text = &mut *lock(&self.text);
        text.console.push(byte);
        if byte == b'\n' {
            let line = String::from_utf8_lossy(&text.console[text.heard..]);
            (text.listener)(line.trim_end(), &self.control());
            text.heard = text.console.len();
        }
    }

    /// Takes what is new in the log and shows the watcher each whole line.
    fn take_log(&self) {
        let text = &mut *lock(&self.text);
        text.log.take(self.low.shared());
        while let Some(line) = text.log.line() {
            (text.watcher)(&line, &self.control());
        }
    }

    fn run_loop(&self, number: u32) -> Result<(), Error> {
        while !self.stop.load(SeqCst) {
            match self.vm.run(number)? {
                Exit::Port(abi::PORT, value) => self.call(number, value),
                Exit::Port(port, _) | Exit::OtherPort(port) => {
                    self.end(End::Broken(format!("port {port:#x} touched")));
                }
                Exit::Device(at, _) if number >= self.arm_cpus => {
                    let what = format!("the monitor's own vCPU went to a device, at {at:#x}");
                    self.end(End::Broken(what));
                }
                Exit::Device(at, mov) => self.device(number, at, mov)?,
                Exit::Nothing => (),
                Exit::Other(what) => self.end(End::Broken(what)),
            }
        }
        Ok(())
    }

    fn call(&self, number: u32, value: u32) {
        match Asked::of(value) {
            Asked::Log => self.take_log(),
            Asked::Ready => {
                self.ready.get_or_init(Instant::now);
                self.changed();
            }
            Asked::Parked => {
                let Some(of) = self.low.registers(number).map(|its| its.parked) else {
                    let what = format!("vCPU {number} is parked and shows no registers");
                    return self.end(End::Broken(what));
                };
                // One that is late for the last park calls again for this one.
                let mut parked = lock(&self.parked);
                if parked.0 == of {
                    parked.1 += 1;
                }
                drop(parked);
                self.changed();
                while self.low.shared().park.load(SeqCst) == of && !self.stop.load(SeqCst) {
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
            Asked::Wider => self.end(End::Broken("a wide machine for nobody".to_owned())),
            Asked::Save => self.end(End::Broken("a list for no translation file".to_owned())),
            Asked::Read { place, count } => {
                let what = format!("{count} reads from place {place} on, of no translation file");
                self.end(End::Broken(what));
            }
            Asked::Ends(end) => self.end(end),
        }
    }

    /// An access outside of memory.
    fn device(&self, number: u32, at: u64, mov: Mov) -> Result<(), Error> {
        /// No register of the serial port. It reads as any other, but late: for `bare`'s case `late`.
        const LATE: u64 = 0xf00;
        let written = self.vm.written(number, mov)?;
        let offset = at.wrapping_sub(LOW_BASE + SERIAL);
        if offset >= SERIAL_LEN {
            let what = if mov.write {
                format!("written: {written:#x}")
            } else {
                "read".to_owned()
            };
            let arm = at.wrapping_sub(LOW_BASE);
            self.end(End::Broken(format!(
                "no device is at {at:#x}, ARM's {arm:#x} ({what})"
            )));
            return Ok(());
        }
        let control = self.control();
        let mut value = 0;
        if mov.write {
            if let Some(byte) = control.serial(|serial| serial.write(offset, written as u32))? {
                self.sent(byte);
            }
        } else {
            if offset == LATE {
                std::thread::sleep(Duration::from_millis(200));
            }
            value = control.serial(|serial| serial.read(offset))?.into();
        }
        self.vm.done(number, mov, value)
    }
}

impl<'a> Machine<'a> {
    /// A machine for the monitor in the flat file `monitor`: one vCPU, 256 MiB of RAM at 1 GiB, and five minutes.
    pub fn new(monitor: Vec<u8>) -> Machine<'a> {
        Machine {
            cpus: 1,
            cpu_numbers: abi::CPUS_BY_16,
            own_cpu: true,
            heap: 64 * MIB,
            cache: 64 * MIB,
            ram: Span {
                at: 1 << 30,
                len: 256 * MIB,
            },
            firmware: (0, Vec::new()),
            load: Vec::new(),
            arm_entry: 1 << 30,
            arm_x0: 0,
            limit: HANGS,
            monitor,
            watcher: Box::new(|_, _| ()),
            listener: Box::new(|_, _| ()),
            look: None,
        }
    }

    /// Calls `watcher` with each line of the log while the vCPU that wrote it waits.
    #[must_use]
    pub fn watch(mut self, watcher: impl FnMut(&str, &Control) + Send + 'a) -> Machine<'a> {
        self.watcher = Box::new(watcher);
        self
    }

    /// Calls `listener` with each line that the ARM system writes to its serial port, while the vCPU that wrote it waits. It can answer
    /// with [`Control::send`].
    #[must_use]
    pub fn listen(mut self, listener: impl FnMut(&str, &Control) + Send + 'a) -> Machine<'a> {
        self.listener = Box::new(listener);
        self
    }

    /// Stops all vCPUs again and again, with so much time between, and shows `look` their registers.
    #[must_use]
    pub fn look(mut self, every: Duration, look: impl FnMut(&[Registers]) + 'a) -> Machine<'a> {
        self.look = Some((every, Box::new(look)));
        self
    }

    /// Runs the machine to its end.
    ///
    /// # Errors
    /// The host could not make the machine. Whatever happens in it is an [`Outcome`].
    pub fn run(self) -> Result<Outcome, Error> {
        let threads = std::thread::available_parallelism().map_or(1, usize::from);
        let own_cpus = u32::from(start::has_own(
            &self.monitor,
            self.own_cpu,
            self.cpus,
            threads,
        ));
        let cpus = self.cpus + own_cpus;
        let of = |len| Span { at: 0, len };
        let firmware = Span {
            at: self.firmware.0,
            len: (self.firmware.1.len() as u64).next_multiple_of(64 << 10),
        };
        let boot = Boot {
            cpus: self.cpus,
            cpu_numbers: self.cpu_numbers,
            heap: of(self.heap),
            cache: of(self.cache),
            ram: self.ram,
            arm_entry: self.arm_entry,
            arm_x0: self.arm_x0,
            tsc_hz: whp::tsc_hz()?,
            apic_hz: whp::apic_hz()?,
            firmware,
            own_cpus,
            // Nothing says whether they do, and a CPU that has them may.
            mwait_leaves: 1,
            ..Boot::default()
        };
        let (boot, end) = start::place(&self.monitor, &boot)?;
        let low = Memory::new(end.next_multiple_of(PAGE))?;
        start::fill(&self.monitor, &boot, |at, bytes| low.put(at, bytes))?;
        let ram = Memory::new(self.ram.len)?;
        for (at, bytes) in &self.load {
            let offset = at.checked_sub(self.ram.at);
            let offset = offset.ok_or_else(|| Error::new(format!("no RAM at {at:#x}")))?;
            ram.put(offset, bytes)?;
        }
        let its = Memory::new(firmware.len.max(PAGE))?;
        its.put(0, &self.firmware.1)?;

        let vm = Partition::new(cpus)?;
        // ARM physical addresses below 4 GiB lie apart from those above.
        let below = (4u64 << 30).saturating_sub(self.ram.at).min(self.ram.len);
        for (memory, offset, at, len) in [
            (&low, 0, 0, low.len as u64),
            (&ram, 0, LOW_BASE + self.ram.at, below),
            (&ram, below, self.ram.at + below, self.ram.len - below),
            (&its, 0, LOW_BASE + firmware.at, firmware.len),
        ] {
            if len > 0 {
                let from = memory.host.as_ptr().wrapping_add(offset as usize);
                // SAFETY: `low`, `ram` and `its` live until the machine is gone.
                unsafe { vm.add_memory(from, at, len)? };
            }
        }
        for number in 0..cpus {
            vm.add_cpu(number)?;
        }
        let common = Common {
            vm,
            arm_cpus: self.cpus,
            low,
            stop: AtomicBool::new(false),
            serial: Mutex::new(Serial::new()),
            text: Mutex::new(Text {
                log: Log::default(),
                console: Vec::new(),
                heard: 0,
                cpus: BTreeMap::new(),
                watcher: self.watcher,
                listener: self.listener,
            }),
            end: Mutex::new(None),
            ended: Condvar::new(),
            ready: OnceLock::new(),
            parked: Mutex::default(),
        };
        let started = Instant::now();
        let end = run_all(&common, cpus, self.limit, self.look);
        let took = started.elapsed();
        let ran = common.ready.get().map_or(Duration::ZERO, Instant::elapsed);
        common.take_log();
        let text = common.text.into_inner();
        let text = text.unwrap_or_else(PoisonError::into_inner);
        let serial = common.serial.into_inner();
        let serial = serial.unwrap_or_else(PoisonError::into_inner);
        let string = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
        Ok(Outcome {
            cpus: match end {
                End::Off | End::Reset => String::new(),
                _ => {
                    text.cpus.into_values().collect::<String>()
                        + &format!("the serial port: {serial}\n")
                }
            },
            end,
            log: string(text.log.bytes),
            console: string(text.console),
            took,
            ran,
        })
    }
}

/// Runs every vCPU on a thread of its own until something ends the machine or the limit passes.
fn run_all(common: &Common, cpus: u32, limit: Duration, mut look: Option<(Duration, Look)>) -> End {
    std::thread::scope(|scope| {
        let one = |number| {
            scope.spawn(move || {
                if let Err(e) = common.run_loop(number) {
                    common.end(End::Broken(format!("vCPU {number}: {e}")));
                }
                let state = common.vm.registers(number, [RIP, CR2, CR3]);
                if let (Ok([rip, cr2, cr3]), Ok(ran)) = (state, common.vm.ran(number)) {
                    let state = format!(
                        "vCPU {number}: rip {rip:x} cr2 {cr2:x} cr3 {cr3:x}, on a CPU for {ran:.1?}\n"
                    );
                    lock(&common.text).cpus.insert(number, state);
                }
            })
        };
        let threads: Vec<_> = (0..cpus).map(one).collect();
        let started = Instant::now();
        let mut panicked = None;
        let end = loop {
            let left = limit.saturating_sub(started.elapsed());
            let wait = look.as_ref().map_or(left, |(every, _)| left.min(*every));
            if let Some(end) = common.wait(wait, || false) {
                break end;
            }
            match &mut look {
                Some((_, look)) if wait < left => panicked = common.look(cpus, look),
                _ => break End::Late,
            }
        };
        common.stop.store(true, SeqCst);
        // Whether it holds for a vCPU that is between its look at `stop` and its next run isn't documented, so it is said until the
        // thread has gone.
        for (number, thread) in (0..).zip(&threads) {
            while !thread.is_finished() {
                common.vm.cancel(number);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        if let Some(panic) = panicked {
            resume_unwind(panic);
        }
        end
    })
}
