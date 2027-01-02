//! The machine: what `abi` asks of a VMM, and nothing more.
use crate::calls::{Asked, End, Log, move_line};
use crate::exits::Counts;
use crate::kvm::{self, CpuidEntry, Fd, MemoryRegion, Regs, Run, Segment};
use crate::places::{SERIAL, SERIAL_LEN, SERIAL_SPI};
use crate::serial::Serial;
use crate::sleep::Stop;
use crate::start::{self, BOOT, IMAGE, LOW_BASE, MIB, PAGE, SHARED, TABLES};
use crate::stored::Stored;
use crate::{Error, Linux, clock, qemu};
use abi::{Boot, Item, Registers, Shared, Span};
use std::any::Any;
use std::collections::BTreeMap;
use std::ffi::c_ulong;
use std::fmt::Write;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

type Watching<'a> = dyn FnMut(&str, &Control) + Send + 'a;
pub(crate) type Watcher<'a> = Box<Watching<'a>>;
type Look<'a> = Box<dyn FnMut(&[Registers]) + 'a>;
type Showing<'a> = dyn FnMut(&[u8]) + Send + 'a;
pub(crate) type Shows<'a> = Box<Showing<'a>>;
/// A terminal at the serial port: what somebody types there, and who shows what the ARM system writes.
pub(crate) struct Terminal<'a> {
    pub(crate) typed: Receiver<Vec<u8>>,
    pub(crate) shows: Shows<'a>,
}

impl Terminal<'_> {
    /// Hands on what is typed until the machine is `over` or nobody can type any more. `send` may refuse it.
    pub(crate) fn types(
        typed: &Receiver<Vec<u8>>,
        over: &AtomicBool,
        send: impl Fn(&[u8]) -> Result<(), Error>,
    ) {
        while !over.load(SeqCst) {
            match typed.recv_timeout(Duration::from_millis(20)) {
                // A machine that takes no interrupt any more has ended for a reason of its own.
                Ok(bytes) => drop(send(&bytes)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

type IsThere<'a> = Box<dyn FnMut(&[Registers]) -> bool + 'a>;
/// So much is between two looks whether a machine is where it is to be [suspended](Machine::suspend_where).
const TRIES: Duration = Duration::from_millis(1);
/// All vCPUs have stopped for a look by then, or never will.
const PARKING: Duration = Duration::from_secs(2);
/// Whatever has run for so long hangs. A machine that needs 9 s of a CPU on a quiet host has needed 100 on a full one whose cores were shared
/// and slow.
const HANGS: Duration = Duration::from_secs(300);
/// No machine gets more than this on top of its limit, however long its vCPUs [waited](left) for the host. With [`HANGS`] it is less than
/// `.config/nextest.toml` gives a test, or a machine that hangs would be ended from outside, without a word on what it did.
const PUT_OFF: Duration = Duration::from_secs(240);

/// A machine that was suspended: all of it but its translation file. With [`Machine::from`] it goes on in a new monitor.
pub struct Saved {
    /// The monitor's bytes, or from QEMU all that it writes of a machine.
    pub state: Vec<u8>,
    /// What the ARM system has written to its serial port so far.
    pub(crate) console: Vec<u8>,
    /// What this program itself has of the machine: nothing of QEMU's.
    pub(crate) own: Option<Parts>,
}

/// All of a machine but what its monitor knows.
pub(crate) struct Parts {
    ram: Memory,
    firmware: Memory,
    /// The lines of the SPIs, as [`Shared`] has them.
    level: [u64; 16],
    raised: [u64; 16],
    serial: Serial,
}

impl Saved {
    /// The same once more. Only a machine without a disk may go on twice from one state.
    ///
    /// # Errors
    /// The host has no memory for it.
    pub fn copy(&self) -> Result<Saved, Error> {
        let own = self.own.as_ref().map(|own| {
            Ok(Parts {
                ram: own.ram.copied()?,
                firmware: own.firmware.copied()?,
                level: own.level,
                raised: own.raised,
                serial: own.serial.clone(),
            })
        });
        Ok(Saved {
            state: self.state.clone(),
            console: self.console.clone(),
            own: own.transpose()?,
        })
    }

    /// Types something into the serial port, whose line moves as it would in a machine that runs: nobody takes that before it goes on.
    ///
    /// # Errors
    /// It is QEMU's machine, whose serial port nobody reaches while it stands still.
    pub fn send(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let own = self.own.as_mut();
        let own = own.ok_or_else(|| Error::new("the serial port is QEMU's"))?;
        let was_up = own.serial.line();
        own.serial.typed(bytes);
        if own.serial.line() && !was_up {
            let (word, bit) = (SERIAL_SPI as usize / 64, 1 << (SERIAL_SPI % 64));
            own.level[word] |= bit;
            own.raised[word] |= bit;
        }
        Ok(())
    }
}

impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "a machine with {} bytes of state", self.state.len())
    }
}

/// Whether an ARM kernel may use 48 bits of address in its own half, and not 47 at most: [`abi::Boot::wide`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Wide {
    /// One that asks for it is refused.
    Never,
    /// Once it asks for it, the machine goes on as a wide one, in a new monitor.
    #[default]
    WhenAsked,
    /// From the start.
    Always,
    /// From the start, in the layout that the monitor asks for where the kernel lies badly for the first.
    Second,
}

impl Wide {
    /// What the machine goes on as, once its monitor has asked.
    fn next(self) -> Option<Wide> {
        match self {
            Wide::WhenAsked => Some(Wide::Always),
            Wide::Always => Some(Wide::Second),
            Wide::Never | Wide::Second => None,
        }
    }
}

/// What to run. [`Machine::new`] has a default for all but the monitor.
pub struct Machine<'a> {
    pub cpus: u32,
    /// How the ARM system numbers them, as `Boot` has it. QEMU's `virt` has them by 16 alone.
    pub cpu_numbers: u32,
    /// What `MIDR_EL1` reads, or 0 for the monitor's own number.
    pub midr: u32,
    /// The monitor gets a vCPU beside those, of which the ARM machine isn't told and which only tells the log each minute's line. Some QEMUs make one for any monitor.
    pub own_cpu: bool,
    /// Bytes for the monitor's heap and for translated code; multiples of 2 MiB.
    pub heap: u64,
    pub cache: u64,
    /// The ARM system's memory, in ARM physical addresses.
    pub ram: Span,
    /// Memory of the firmware's own, apart from that: where it is, and what is in it at the start.
    pub firmware: (u64, Vec<u8>),
    /// An AES engine that the monitor answers for itself. No device is behind it: what the monitor leaves to the VMM ends the machine.
    pub engine: abi::Engine,
    /// What is in the RAM at the start: an ARM physical address and the bytes there.
    pub load: Vec<(u64, Vec<u8>)>,
    pub arm_entry: u64,
    pub arm_x0: u64,
    /// The translation file: made if it isn't there.
    pub store: Option<PathBuf>,
    /// Its length, unless it is longer already: a multiple of 4096.
    pub store_len: u64,
    /// The host has no memory to spare: so often it gives up all that it has of the file, and reads it from the disk again when somebody
    /// asks for it.
    pub forgets: Option<Duration>,
    /// The host has nothing of the file in memory, and its disk takes so much longer for each read.
    pub disk_takes: Option<Duration>,
    /// What each vCPU counts of itself for [`Control::counts`]: events of the CPU by AMD's numbers, the unit's mask in
    /// bits 8 to 15 and what is above 255 of the number from bit 32 on. Bit 16 is for one that counts in ring 3 alone, where
    /// ARM's code runs, and bit 17 for ring 0, the monitor's. A guest has five counters at least.
    pub count: Vec<u64>,
    /// The CPU says that it has no instructions for SHA.
    pub without_sha: bool,
    /// The CPU says that it has nothing of AVX-512, as many PCs' CPUs don't.
    pub without_avx512: bool,
    /// The CPU says that it can't tell apart whose the entries of its TLB are: PCID and INVPCID, which some PCs' CPUs lack too.
    pub without_pcid: bool,
    /// KVM doesn't tell the monitor which vCPUs are off their CPUs. Whoever waits for one has only what the monitor itself knows of it.
    pub without_steal_time: bool,
    /// The vCPUs' APICs have no timer that comes at a value of the time-stamp counter, as on Windows with AMD's CPUs.
    pub without_deadline: bool,
    /// KVM has nothing of Hyper-V's interface, as one that was built without it. Then nobody can have it throw a vCPU out of the guest.
    pub without_hyperv: bool,
    /// The host keeps this vCPU out of the guest for so long, again and again with as much time between, as one does that fetches memory
    /// from a slow disk.
    pub keeps_out: Option<(u32, Duration)>,
    /// The host has small pages for the ARM memory, as one whose free memory is in pieces.
    pub small_pages: bool,
    /// The same for the monitor's own memory, where the translated code is: small pages alone, or large ones wherever the host can. If
    /// `None`, what the host does by itself.
    pub small_own_pages: Option<bool>,
    /// The CPU may wait for a word to change without leaving the machine, if this KVM can have it so.
    pub waits_inside: bool,
    /// The machine is stopped after this long, however it is doing. While a vCPU wants to run and the host has no CPU for
    /// it the time doesn't count, but after ten times this it ends all the same.
    pub limit: Duration,
    /// The machine goes on from there. All that says what is in memory at the start is not used then.
    pub from: Option<Saved>,
    /// It doesn't go on from there: the monitor only looks whether it could, and it ends by [`End::Fits`] or [`End::NoState`]. The translation
    /// file is left alone.
    pub looks_only: bool,
    /// Whether the ARM kernel may use 48 bits of address in its own half.
    pub wide: Wide,
    /// It is suspended when it has been ready for so long, if it runs so long. That ends it here, by [`End::Suspended`]. QEMU's counts from
    /// when it was let go, and is suspended once its monitor has started, if that is later.
    pub suspend: Option<Duration>,
    /// The host sleeps once, when the machine has been ready for so long. Its time-stamp counter has run on by so many seconds
    /// then, or gone back, as one that began anew. The guest is to see nothing of it.
    pub host_sleeps: Option<(Duration, i64)>,
    pub(crate) is_there: Option<IsThere<'a>>,
    pub(crate) linux: Option<Linux>,
    pub monitor: Vec<u8>,
    pub(crate) watcher: Watcher<'a>,
    pub(crate) listener: Watcher<'a>,
    pub(crate) terminal: Option<Terminal<'a>>,
    pub(crate) look: Option<(Duration, Look<'a>)>,
}

/// All that a run left.
#[derive(Debug)]
pub struct Outcome {
    pub end: End,
    /// The monitor's log.
    pub log: String,
    /// What the ARM system wrote to its serial port.
    pub console: String,
    /// Every vCPU's registers, what the serial port holds and who sends interrupts, where the end was neither off nor a reset. From QEMU, its own words:
    /// errors, and the registers of the vCPU that stopped the machine.
    pub cpus: String,
    pub took: Duration,
    /// How much of that was behind the monitor's own start. In QEMU that start is part of it.
    pub ran: Duration,
    /// How often a vCPU had to wait for a disk as it touched memory, and for how long with [`Machine::forgets`], all of them together.
    pub waits: (u64, Duration),
    pub saved: Option<Saved>,
    /// What each vCPU did when, if the monitor counts and this machine is no QEMU's: `timeline.rs` in the monitor has its form.
    pub timeline: Vec<u8>,
    /// How many bytes of code the monitor's own page tables lead to at the end by entries of 2 MiB and how many by entries of 4 KiB, with
    /// [`Machine::small_own_pages`].
    pub code: Option<[u64; 2]>,
}

/// What a watcher can do to the running machine.
pub struct Control<'a>(pub(crate) Devices<'a>);

/// Whose interrupt lines and serial port they are.
pub(crate) enum Devices<'a> {
    Own(Own<'a>),
    Qemu(&'a qemu::Wires),
}

pub(crate) struct Own<'a> {
    vm: &'a Fd,
    shared: &'a Shared,
    serial: &'a Mutex<Serial>,
    exits: &'a [Counts],
    /// The one that waits, and how many counters it has.
    writer: Option<(&'a Fd, usize)>,
    low: &'a Memory,
    /// What the monitor's log says so far, for whoever hears the serial port.
    log: &'a [u8],
    turns: &'a Turns,
}

impl Control<'_> {
    /// Has all other vCPUs count other events from now on, as many as before, each from 0, and tells how much there was of the
    /// last ones since then, in all of them together. `None`: this one has no counters, or one of them didn't answer in time,
    /// as it waits for something that whoever calls this holds, and those that did count what is new.
    #[must_use]
    pub fn others(&self, events: &[u64]) -> Option<Vec<u64>> {
        match &self.0 {
            Devices::Own(own) => {
                let many = own.writer.map(|(_, many)| many)?;
                (many == events.len()).then(|| own.turns.ask(events))?
            }
            Devices::Qemu(_) => None,
        }
    }

    /// Sets the level of a shared peripheral interrupt, 0 being the ARM system's interrupt 32.
    ///
    /// # Errors
    /// KVM, or QEMU, refused the interrupt.
    pub fn line(&self, spi: usize, up: bool) -> Result<(), Error> {
        match &self.0 {
            Devices::Own(own) => own.line(spi, up),
            Devices::Qemu(wires) => wires.line(spi, up),
        }
    }

    /// What KVM has counted since the start, of all vCPUs together, by its own names: `exits` are all that left the
    /// virtual machine. Nothing if it is QEMU's machine, or if this KVM tells nothing.
    #[must_use]
    pub fn exits(&self) -> BTreeMap<String, u64> {
        let mut sums = BTreeMap::new();
        if let Devices::Own(own) = &self.0 {
            own.exits.iter().for_each(|counts| counts.add_to(&mut sums));
        }
        sums
    }

    /// How much there was so far of each of [`Machine::count`], in the vCPU that wrote the line and waits. `None` if there
    /// is no such vCPU, if this KVM gives it no such counters, as on Intel's CPUs with cores of two kinds, or in QEMU.
    #[must_use]
    pub fn counts(&self) -> Option<Vec<u64>> {
        match &self.0 {
            Devices::Own(own) => own.writer.and_then(|(vcpu, many)| vcpu.counted(many)),
            Devices::Qemu(_) => None,
        }
    }

    /// [`Outcome::timeline`] as it is now, for whoever hears the serial port. The vCPUs go on writing it.
    #[must_use]
    pub fn timeline(&self) -> Vec<u8> {
        match &self.0 {
            Devices::Own(own) => timeline(&String::from_utf8_lossy(own.log))
                .and_then(|(at, len)| own.low.copy(at, len))
                .unwrap_or_default(),
            Devices::Qemu(_) => Vec::new(),
        }
    }

    /// Has that vCPU count other events from now on, as many as before, each from 0. False if it can't.
    #[must_use]
    pub fn count(&self, events: &[u64]) -> bool {
        match &self.0 {
            Devices::Own(own) => own
                .writer
                .is_some_and(|(vcpu, many)| many == events.len() && vcpu.count(events)),
            Devices::Qemu(_) => false,
        }
    }

    /// Types something into the serial port.
    ///
    /// # Errors
    /// KVM refused the interrupt that tells the ARM system, or QEMU has gone.
    pub fn send(&self, bytes: &[u8]) -> Result<(), Error> {
        match &self.0 {
            Devices::Own(own) => own.serial(|serial| serial.typed(bytes)),
            Devices::Qemu(wires) => wires.send(bytes),
        }
    }
}

impl Own<'_> {
    fn line(&self, spi: usize, up: bool) -> Result<(), Error> {
        self.vm
            .interrupt(move_line(self.shared, spi, up), abi::VECTOR)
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

/// So many reads of the translation file go to a disk at once.
const DISK_READS: usize = 8;
/// A read of the translation file that took longer is told of behind the monitor's log.
const SLOW: Duration = Duration::from_millis(100);

/// Memory for the machine, unmapped at the end.
pub(crate) struct Memory {
    /// At the start of a large page of the host's.
    host: NonNull<u8>,
    len: usize,
    /// What it lies in.
    mapping: (NonNull<u8>, usize),
}
// SAFETY: it is plain memory, and every shared use of it goes through atomics or raw copies.
unsafe impl Send for Memory {}
// SAFETY: as above.
unsafe impl Sync for Memory {}

impl Memory {
    pub(crate) fn new(len: u64) -> Result<Memory, Error> {
        // As QEMU, which doesn't ask for large pages for what the monitor writes first. Where the host has few free ones it looks for them at that
        // very write, which stopped a vCPU for up to 145 ms.
        Memory::with(len, libc::MADV_NORMAL)
    }

    /// `pages`: `MADV_NORMAL`, for what the host does by itself, `MADV_HUGEPAGE` or `MADV_NOHUGEPAGE`.
    fn with(len: u64, pages: i32) -> Result<Memory, Error> {
        const LARGE: usize = 2 << 20;
        let len = len as usize;
        // Linux puts a mapping at the start of a large page only if its length is a multiple of that, and KVM maps large ones only where they
        // begin at the same place for the machine as for the host. So there is room to begin there.
        let whole = len + LARGE;
        let (access, flags) = (
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
        );
        // SAFETY: a new mapping at an address of the kernel's choice.
        let at = unsafe { libc::mmap(std::ptr::null_mut(), whole, access, flags, -1, 0) };
        let from = (at != libc::MAP_FAILED)
            .then(|| NonNull::new(at.cast::<u8>()))
            .flatten();
        let Some(from) = from else {
            return Err(Error::new(format!(
                "mapping {len} bytes: {}",
                io::Error::last_os_error()
            )));
        };
        let before = from.align_offset(LARGE);
        // SAFETY: that is less than a large page, and the mapping has room for one more than `len`.
        let host = unsafe { from.add(before) };
        // A refusal is no matter: what runs there is the same.
        // SAFETY: the range is in the mapping just made.
        unsafe { libc::madvise(host.as_ptr().cast(), len, pages) };
        Ok(Memory {
            host,
            len,
            mapping: (from, whole),
        })
    }

    pub(crate) fn put(&self, at: u64, bytes: &[u8]) -> Result<(), Error> {
        let at = at as usize;
        if at.checked_add(bytes.len()).is_none_or(|end| end > self.len) {
            return Err(Error::new(format!(
                "{} bytes don't fit at {at:#x}",
                bytes.len()
            )));
        }
        // SAFETY: `at` is inside the mapping.
        let to = unsafe { self.host.add(at) };
        // SAFETY: the range is inside the mapping, checked above, and `bytes` is not part of it.
        unsafe { to.copy_from_nonoverlapping(NonNull::from(bytes).cast(), bytes.len()) };
        Ok(())
    }

    pub(crate) fn copy(&self, at: u64, len: u64) -> Option<Vec<u8>> {
        let (at, len) = (usize::try_from(at).ok()?, usize::try_from(len).ok()?);
        if at.checked_add(len)? > self.len {
            return None;
        }
        let mut bytes = vec![0; len];
        // SAFETY: `at` is inside the mapping.
        let from = unsafe { self.host.add(at) };
        // SAFETY: the range is inside the mapping, checked above, and `bytes` is not part of it.
        unsafe { from.copy_to_nonoverlapping(NonNull::from(&mut *bytes).cast(), len) };
        Some(bytes)
    }

    /// How many bytes that may run, the monitor's own, the page tables from `cr3` on lead to by entries of 2 MiB, and how many by those of
    /// 4 KiB.
    fn code(&self, cr3: u64) -> [u64; 2] {
        const PRESENT: u64 = 1;
        const LEAF: u64 = 1 << 7;
        const NO_EXECUTE: u64 = 1 << 63;
        const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
        let entries = |table: u64| {
            let bytes = self.copy(table & ADDRESS, PAGE).unwrap_or_default();
            let (words, _) = bytes.as_chunks::<8>();
            let words: Vec<_> = words.iter().map(|word| u64::from_le_bytes(*word)).collect();
            words.into_iter().filter(|entry| entry & PRESENT != 0)
        };
        let top = self.copy(cr3 & ADDRESS, PAGE).unwrap_or_default();
        let (top, _) = top.as_chunks::<8>();
        let own = abi::MONITOR_SLOTS.chain([abi::WIDE_SLOT]);
        let own = own.filter_map(|slot| Some(u64::from_le_bytes(*top.get(slot as usize)?)));
        let runs = |entry: &u64| entry & NO_EXECUTE == 0;
        let mut code = [0; 2];
        for entry in own
            .filter(|entry| entry & PRESENT != 0)
            .flat_map(entries)
            .flat_map(entries)
        {
            if entry & LEAF == 0 {
                code[1] += PAGE * entries(entry).filter(runs).count() as u64;
            } else if runs(&entry) {
                code[0] += 2 * MIB;
            }
        }
        code
    }

    /// Whether the memory that an item names is inside.
    pub(crate) fn has(&self, item: &Item) -> bool {
        let end = item.at.checked_add(item.len);
        end.is_some_and(|end| end <= self.len as u64)
    }

    /// Reads what an item says from the file, with these flags of `preadv2`. Whether all of it is there.
    pub(crate) fn fill(&self, file: &File, item: &Item, flags: libc::c_int) -> bool {
        if !self.has(item) {
            return false;
        }
        let mut had = 0;
        while had < item.len {
            // SAFETY: inside the mapping, as checked above.
            let to = unsafe { self.host.add((item.at + had) as usize) };
            let (left, at) = ((item.len - had) as usize, (item.to + had) as i64);
            let to = libc::iovec {
                iov_base: to.as_ptr().cast(),
                iov_len: left,
            };
            // SAFETY: the kernel writes to the mapping alone, where the monitor looks at nothing until this is done.
            let some = unsafe { libc::preadv2(file.as_raw_fd(), &raw const to, 1, at, flags) };
            if some <= 0 {
                return false;
            }
            had += some as u64;
        }
        true
    }

    pub(crate) fn shared(&self) -> &Shared {
        // SAFETY: the page is inside the low mapping, which is longer than this.
        let at = unsafe { self.host.add(SHARED as usize) };
        // SAFETY: aligned, zeroed, and made of atomics and cells alone.
        unsafe { at.cast::<Shared>().as_ref() }
    }

    /// What the monitor wants done with the translation file, if that is inside.
    pub(crate) fn items(&self, at: u64, count: u64) -> Option<&[Item]> {
        if count > abi::ITEMS {
            return None;
        }
        let end = at.checked_add(count * size_of::<Item>() as u64)?;
        if at == 0 || !at.is_multiple_of(8) || end > self.len as u64 {
            return None;
        }
        // SAFETY: inside the mapping, as checked above.
        let from = unsafe { self.host.add(at as usize) };
        // SAFETY: aligned and inside, and any bytes are numbers. The monitor changes none of them until they are done.
        Some(unsafe { std::slice::from_raw_parts(from.cast().as_ptr(), count as usize) })
    }

    /// What the monitor says of a vCPU at `at`, if that is inside.
    fn registers(&self, at: u64) -> Option<Registers> {
        let end = at.checked_add(size_of::<Registers>() as u64)?;
        if at == 0 || !at.is_multiple_of(8) || end > self.len as u64 {
            return None;
        }
        // SAFETY: inside the mapping, as checked above.
        let from = unsafe { self.host.add(at as usize) };
        // SAFETY: aligned and inside; any bytes are numbers, and the vCPU whose they are has stopped.
        Some(unsafe { from.cast().read() })
    }

    fn region(&self, slot: u32, at: u64, offset: u64, size: u64) -> MemoryRegion {
        let host = self.host.as_ptr() as u64 + offset;
        MemoryRegion {
            slot,
            flags: 0,
            at,
            size,
            host,
        }
    }
}

impl Memory {
    /// All bytes, as they are now, elsewhere.
    fn copied(&self) -> Result<Memory, Error> {
        let copy = Memory::new(self.len as u64)?;
        const CHUNK: usize = PAGE as usize;
        for at in (0..self.len).step_by(CHUNK) {
            // SAFETY: inside the mapping.
            let from = unsafe { self.host.add(at) };
            // SAFETY: a whole page of the mapping, whose length is a multiple of that, and it is aligned.
            let page = unsafe { from.cast::<[u64; CHUNK / 8]>().read_volatile() };
            // So most of it stays as the kernel gives it.
            if page.iter().any(|&word| word != 0) {
                // SAFETY: the copy is as long.
                let to = unsafe { copy.host.add(at) };
                // SAFETY: as above.
                unsafe { to.cast().write(page) };
            }
        }
        Ok(copy)
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: the mapping is ours, and nothing refers to it any more.
        unsafe { libc::munmap(self.mapping.0.as_ptr().cast(), self.mapping.1) };
    }
}

/// What one vCPU's thread asks of the counters of the others, which only their own threads can read while they run.
struct Turns {
    /// How often something was asked.
    asked: AtomicU32,
    asks: Mutex<Asks>,
    /// Each vCPU's thread, by its own name. 0: it doesn't run.
    threads: Vec<AtomicU64>,
}

#[derive(Default)]
struct Asks {
    events: Vec<u64>,
    /// What each has answered; the last one's by [`Turns::asked`].
    told: Vec<Option<Vec<u64>>>,
}

/// An answer takes the time of a signal, and much longer only if a thread has no CPU.
const ANSWERING: Duration = Duration::from_millis(20);

impl Turns {
    fn new(cpus: u32) -> Turns {
        Turns {
            asked: AtomicU32::new(0),
            asks: Mutex::default(),
            threads: (0..cpus).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    /// Ends each other thread's KVM_RUN until all have answered.
    fn ask(&self, events: &[u64]) -> Option<Vec<u64>> {
        // SAFETY: asks for this thread's own name.
        let own = unsafe { libc::pthread_self() } as u64;
        // Nothing is asked of this one, which counts as before.
        let told = |thread: &AtomicU64| (thread.load(SeqCst) == own).then(Vec::new);
        *lock(&self.asks) = Asks {
            events: events.to_vec(),
            told: self.threads.iter().map(told).collect(),
        };
        self.asked.fetch_add(1, SeqCst);
        let begun = Instant::now();
        loop {
            let mut sums = vec![0; events.len()];
            let mut all = true;
            for (thread, told) in self.threads.iter().zip(&lock(&self.asks).told) {
                let to = thread.load(SeqCst);
                if let Some(told) = told {
                    sums.iter_mut().zip(told).for_each(|(sum, n)| *sum += n);
                } else if to != 0 {
                    all = false;
                    interrupt(to);
                }
            }
            if all || begun.elapsed() > ANSWERING {
                return all.then_some(sums);
            }
            std::thread::sleep(Duration::from_micros(20));
        }
    }

    /// `heard`: what this thread has answered so far.
    fn answer(&self, number: u32, vcpu: &Fd, heard: &mut u32) {
        if self.asked.load(SeqCst) == *heard {
            return;
        }
        let Asks { events, told } = &mut *lock(&self.asks);
        *heard = self.asked.load(SeqCst);
        if let Some(told @ None) = told.get_mut(number as usize) {
            *told = vcpu.counted(events.len()).filter(|_| vcpu.count(events));
        }
    }
}

/// Ends a call of the kernel's in the thread of that name, which has not been joined.
fn interrupt(thread: u64) {
    // SAFETY: the name is good until the thread is joined, and the signal's handler does nothing.
    unsafe { libc::pthread_kill(thread as libc::pthread_t, libc::SIGRTMIN()) };
}

/// What the vCPUs' threads share.
struct Common<'a> {
    vm: Fd,
    /// The ARM machine's vCPUs. One of the monitor's own has this number.
    arm_cpus: u32,
    low: Memory,
    run_size: usize,
    /// Set at the end; every vCPU then leaves.
    stop: AtomicBool,
    /// All vCPUs have left.
    gone: AtomicBool,
    serial: Mutex<Serial>,
    text: Mutex<Text<'a>>,
    /// The translation file.
    store: Option<Stored>,
    /// [`Outcome::waits`], in microseconds.
    faults: AtomicU64,
    asleep: AtomicU64,
    end: Mutex<Option<End>>,
    ended: Condvar,
    /// Since when the monitor is, for the first ARM instruction.
    ready: OnceLock<Instant>,
    /// The monitor has asked for a [wide](Wide) machine.
    wider: AtomicBool,
    /// The number of the last park, and how many vCPUs have stopped for it.
    parked: Mutex<(u32, u32)>,
    /// Of each vCPU that KVM tells of.
    exits: Vec<Counts>,
    /// How many of its own each vCPU has, if KVM gave them.
    counters: Option<usize>,
    turns: Turns,
    /// For the host's sleep.
    stands: Stop,
    /// As [`Machine::keeps_out`] says, and whether that vCPU is to stay out once more.
    keeps_out: Option<(u32, Duration)>,
    stays_out: AtomicBool,
}

struct Text<'a> {
    /// The watcher has seen each line that it gave out.
    log: Log,
    console: Vec<u8>,
    /// How much of `console` the listener has heard.
    heard: usize,
    cpus: BTreeMap<u32, String>,
    watcher: &'a mut Watching<'a>,
    listener: &'a mut Watching<'a>,
    shows: Option<&'a mut Showing<'a>>,
}

pub(crate) fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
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

    /// Has all vCPUs stop, and gives their registers. They go on when `park` is 0 again. `None`: the machine has ended, or the monitor is not
    /// that far yet.
    fn park(&self, cpus: u32) -> Option<Vec<Registers>> {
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
        let all: Option<Vec<_>> = (0..cpus).map(|cpu| self.registers(cpu)).collect();
        let whole = all.filter(|all| {
            parked() == cpus && all.iter().all(|registers| registers.parked == number)
        });
        if whole.is_none() {
            let parked = parked();
            self.end(End::Broken(format!(
                "{parked} of {cpus} vCPUs stopped for park {number}"
            )));
        }
        whole
    }

    /// What the monitor shows of a vCPU.
    fn registers(&self, cpu: u32) -> Option<Registers> {
        let shared = self.low.shared();
        let at = shared.registers_at.load(SeqCst);
        let size = shared.registers_size.load(SeqCst);
        self.low.registers(at + u64::from(cpu) * size)
    }

    /// Shows `look` the registers of all vCPUs of the ARM machine. Gives its panic, if there was one.
    fn look(&self, cpus: u32, look: &mut Look) -> Option<Box<dyn Any + Send>> {
        let mut all = self.park(cpus)?;
        all.truncate(self.arm_cpus as usize);
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| look(&all))) {
            // The other threads end first, or nobody ever hears of it.
            self.end(End::Broken("a look at the registers panicked".to_owned()));
            return Some(panic);
        }
        // Nobody waits until they have gone on: the next park has another number.
        self.low.shared().park.store(0, SeqCst);
        None
    }

    /// Stops the machine for good, whole, if it is where it is to be, or finds out why it ended before. Gives the panic of `is_there`, if
    /// there was one.
    fn suspend(&self, cpus: u32, is_there: Option<&mut IsThere>) -> Option<Box<dyn Any + Send>> {
        let all = self.park(cpus)?;
        let is_there = is_there.map_or(Ok(true), |is_there| {
            catch_unwind(AssertUnwindSafe(|| is_there(&all)))
        });
        match is_there {
            Ok(true) => self.end(End::Suspended),
            // Nobody waits until they have gone on: the next park has another number.
            Ok(false) => self.low.shared().park.store(0, SeqCst),
            Err(panic) => {
                // The other threads end first, or nobody ever hears of it.
                self.end(End::Broken("a look at the registers panicked".to_owned()));
                return Some(panic);
            }
        }
        None
    }

    /// The monitor's part of a machine that is suspended.
    fn state(&self) -> Option<Vec<u8>> {
        let shared = self.low.shared();
        let (at, len) = (shared.state_at.load(SeqCst), shared.state_len.load(SeqCst));
        (at != 0 && len <= abi::STATE_LEN).then(|| self.low.copy(at, len))?
    }

    /// Something that [`Common::wait`] may wait for.
    fn changed(&self) {
        drop(lock(&self.end));
        self.ended.notify_all();
    }

    fn end(&self, how: End) {
        lock(&self.end).get_or_insert(how);
        self.ended.notify_all();
    }

    fn devices<'b>(&'b self, vcpu: Option<&'b Fd>) -> Own<'b> {
        Own {
            vm: &self.vm,
            shared: self.low.shared(),
            serial: &self.serial,
            exits: &self.exits,
            writer: vcpu.zip(self.counters),
            low: &self.low,
            log: &[],
            turns: &self.turns,
        }
    }

    /// A byte from the serial port. A terminal shows it, and the listener hears of each whole line.
    fn sent(&self, vcpu: &Fd, byte: u8) {
        let text = &mut *lock(&self.text);
        if let Some(shows) = &mut text.shows {
            shows(&[byte]);
        }
        text.console.push(byte);
        if byte == b'\n' {
            let line = String::from_utf8_lossy(&text.console[text.heard..]);
            let control = Control(Devices::Own(Own {
                log: &text.log.bytes,
                ..self.devices(Some(vcpu))
            }));
            (text.listener)(line.trim_end(), &control);
            text.heard = text.console.len();
        }
    }

    /// Takes what is new in the log and shows the watcher each whole line.
    fn take_log(&self) {
        let text = &mut *lock(&self.text);
        text.log.take(self.low.shared());
        while let Some(line) = text.log.line() {
            (text.watcher)(&line, &Control(Devices::Own(self.devices(None))));
        }
    }
}

impl<'a> Machine<'a> {
    /// A machine for the monitor in the flat file `monitor`: one vCPU, 256 MiB of RAM at 1 GiB, and
    /// ten seconds.
    pub fn new(monitor: Vec<u8>) -> Machine<'a> {
        Machine {
            cpus: 1,
            cpu_numbers: abi::CPUS_BY_16,
            midr: 0,
            own_cpu: false,
            heap: 64 * MIB,
            cache: 64 * MIB,
            ram: Span {
                at: 1 << 30,
                len: 256 * MIB,
            },
            firmware: (0, Vec::new()),
            engine: abi::Engine::default(),
            load: Vec::new(),
            arm_entry: 1 << 30,
            arm_x0: 0,
            store: None,
            store_len: 1 << 30,
            forgets: None,
            disk_takes: None,
            count: Vec::new(),
            without_sha: false,
            without_avx512: false,
            without_pcid: false,
            without_steal_time: false,
            without_deadline: false,
            without_hyperv: false,
            keeps_out: None,
            small_pages: false,
            small_own_pages: None,
            waits_inside: true,
            limit: HANGS,
            linux: None,
            monitor,
            watcher: Box::new(|_, _| ()),
            listener: Box::new(|_, _| ()),
            terminal: None,
            look: None,
            from: None,
            looks_only: false,
            wide: Wide::default(),
            suspend: None,
            host_sleeps: None,
            is_there: None,
        }
    }

    /// Loads a kernel, to be started in place of what `arm_entry` said.
    #[must_use]
    pub fn boot(mut self, linux: Linux) -> Machine<'a> {
        self.linux = Some(linux);
        self
    }

    /// Calls `watcher` with each line of the log while the vCPU that wrote it waits; in QEMU, a moment
    /// after.
    #[must_use]
    pub fn watch(mut self, watcher: impl FnMut(&str, &Control) + Send + 'a) -> Machine<'a> {
        self.watcher = Box::new(watcher);
        self
    }

    /// Calls `listener` with each line that the ARM system writes to its serial port, while the vCPU
    /// that wrote it waits; in QEMU, a moment after. It can answer with [`Control::send`].
    #[must_use]
    pub fn listen(mut self, listener: impl FnMut(&str, &Control) + Send + 'a) -> Machine<'a> {
        self.listener = Box::new(listener);
        self
    }

    /// Joins a terminal to the serial port, for a person: `shows` gets each byte that the ARM system writes, as it comes and before the line
    /// has its end, while the vCPU that wrote it waits, and what arrives by `typed` is typed there.
    #[must_use]
    pub fn terminal(
        mut self,
        typed: Receiver<Vec<u8>>,
        shows: impl FnMut(&[u8]) + Send + 'a,
    ) -> Machine<'a> {
        let shows = Box::new(shows);
        self.terminal = Some(Terminal { typed, shows });
        self
    }

    /// Stops all vCPUs again and again, with so much time between, and shows `look` their registers.
    #[must_use]
    pub fn look(mut self, every: Duration, look: impl FnMut(&[Registers]) + 'a) -> Machine<'a> {
        self.look = Some((every, Box::new(look)));
        self
    }

    /// Has it suspended once `is_there` says so of its vCPUs' registers, which it is asked every millisecond from the first ARM instruction on.
    /// A time alone doesn't say what a machine is doing: on a full host it may not have begun. A vCPU that is off, or that sleeps by
    /// `SYSTEM_SUSPEND` and would start anew, is not `on`.
    #[must_use]
    pub fn suspend_where(mut self, is_there: impl FnMut(&[Registers]) -> bool + 'a) -> Machine<'a> {
        self.suspend = Some(Duration::ZERO);
        self.is_there = Some(Box::new(is_there));
        self
    }

    /// Runs the machine to its end: here, or in the QEMU that the environment's `ROOTSTOCK_QEMU`
    /// names.
    ///
    /// # Errors
    /// The host could not make the machine, or the kernel is no arm64 kernel or doesn't fit into the
    /// memory. Whatever happens in it is an [`Outcome`].
    pub fn run(mut self) -> Result<Outcome, Error> {
        if let Some(program) = std::env::var_os("ROOTSTOCK_QEMU") {
            return qemu::run(self, program.as_ref());
        }
        clock::check()?;
        let (mut all, mut wider) = self.run_once()?;
        while wider {
            let Some(next) = self.wide.next() else {
                return Err(Error::new("the monitor asks for a wide machine once more"));
            };
            self.wide = next;
            self.from = all.saved.take();
            self.limit = self.limit.saturating_sub(all.took);
            self.suspend = self.suspend.map(|after| after.saturating_sub(all.ran));
            let host_sleeps = self.host_sleeps.take();
            self.host_sleeps = host_sleeps.map(|(after, by)| (after.saturating_sub(all.ran), by));
            let last;
            (last, wider) = self.run_once()?;
            all = Outcome {
                log: all.log + &last.log,
                took: all.took + last.took,
                ran: all.ran + last.ran,
                waits: (all.waits.0 + last.waits.0, all.waits.1 + last.waits.1),
                ..last
            };
        }
        Ok(all)
    }

    /// Until this monitor ends, and whether it ended so that the machine goes on as a wide one.
    fn run_once(&mut self) -> Result<(Outcome, bool), Error> {
        let from = self.from.take();
        if let Some(linux) = self.linux.take_if(|_| from.is_none()) {
            let placed = linux.place((self.cpus, self.cpu_numbers), self.ram)?;
            self.load.extend(placed.load);
            self.arm_entry = placed.entry;
            self.arm_x0 = placed.x0;
        }
        let system = Fd::system()?;
        let vm = system.make("KVM_CREATE_VM", kvm::CREATE_VM, 0)?;
        vm.enable(kvm::CAP_SPLIT_IRQCHIP, 24)?;
        // Only before there are vCPUs. `hlt` still leaves the machine, so that a vCPU that sleeps has no CPU.
        let may = vm.call(
            "KVM_CHECK_EXTENSION",
            kvm::CHECK_EXTENSION,
            kvm::CAP_DISABLE_EXITS.into(),
        )?;
        let waits_inside = self.waits_inside && may as u64 & kvm::EXITS_OF_MWAIT != 0;
        if waits_inside {
            vm.enable(kvm::CAP_DISABLE_EXITS, kvm::EXITS_OF_MWAIT)?;
        }
        let run_size = system.call("KVM_GET_VCPU_MMAP_SIZE", kvm::GET_VCPU_MMAP_SIZE, 0)? as usize;
        let deadline = system.call(
            "KVM_CHECK_EXTENSION",
            kvm::CHECK_EXTENSION,
            kvm::CAP_TSC_DEADLINE_TIMER,
        )?;
        if deadline == 0 {
            return Err(Error::new("this KVM has no TSC deadline timer"));
        }
        let own_cpus = u32::from(self.own_cpu);
        let vcpus = (0..self.cpus + own_cpus)
            .map(|n| vm.make("KVM_CREATE_VCPU", kvm::CREATE_VCPU, c_ulong::from(n)))
            .collect::<Result<Vec<_>, _>>()?;
        let Some(first) = vcpus.first() else {
            return Err(Error::new("a machine of no vCPUs"));
        };
        // By KVM's documentation it fails where the host's counter is unstable.
        let khz = first.call("KVM_GET_TSC_KHZ", kvm::GET_TSC_KHZ, 0);
        let khz = khz.map_err(|e| {
            clock::refusal(&format!(
                "KVM gives no rate of the time-stamp counter ({e})"
            ))
        })?;
        let tsc_hz = khz as u64 * 1000;

        let store = self.store.as_deref().filter(|_| !self.looks_only);
        let store = store.map(|path| open(path, self.store_len)).transpose()?;
        let stored = store.as_ref().map(|(_, len)| *len);
        let low = self.monitors(tsc_hz, (own_cpus, waits_inside), stored, from.as_ref())?;
        let (serial, mut console) = (Serial::new(), Vec::new());
        let (ram, firmware, serial) = match from {
            None => (self.memory()?, self.firmwares()?, serial),
            Some(saved) => {
                console = saved.console;
                let own = saved.own;
                let own = own.ok_or_else(|| Error::new("the machine was suspended in QEMU"))?;
                (own.ram, own.firmware, own.serial)
            }
        };
        if (ram.len as u64, firmware.len as u64) != (self.ram.len, self.firmware().len.max(PAGE)) {
            return Err(Error::new(
                "the machine that was suspended had other memory",
            ));
        }
        let low_len = low.len as u64;
        let mut regions = vec![low.region(0, 0, 0, low_len)];
        // ARM physical addresses below 4 GiB lie apart from those above.
        let below = (4u64 << 30).saturating_sub(self.ram.at).min(self.ram.len);
        if below > 0 {
            regions.push(ram.region(1, LOW_BASE + self.ram.at, 0, below));
        }
        if below < self.ram.len {
            let at = self.ram.at + below;
            regions.push(ram.region(2, at, below, self.ram.len - below));
        }
        if self.firmware().len > 0 {
            let Span { at, len } = self.firmware();
            regions.push(firmware.region(3, LOW_BASE + at, 0, len));
        }
        for region in regions {
            // SAFETY: `low`, `ram` and `firmware` live until after the last vCPU has left.
            unsafe { vm.add_memory(region)? };
        }

        let cpuid = system.supported_cpuid()?;
        let throws_out = system.throws_out()? && !self.without_hyperv;
        let mut counted = true;
        for (n, vcpu) in (0..).zip(&vcpus) {
            let mut own = cpuid.clone();
            let count = own.count as usize;
            for entry in &mut own.entries[..count] {
                own_cpuid(entry, n, vcpus.len() as u32);
                if self.without_sha && (entry.function, entry.index) == (7, 0) {
                    entry.ebx &= !(1 << 29);
                }
                if self.without_avx512 {
                    match (entry.function, entry.index) {
                        // F, DQ, IFMA, CD, BW, VL; and VBMI, VBMI2, VNNI, BITALG, VPOPCNTDQ.
                        (7, 0) => {
                            entry.ebx &= !(1 << 16 | 1 << 17 | 1 << 21 | 1 << 28 | 3 << 30);
                            entry.ecx &= !(1 << 1 | 1 << 6 | 1 << 11 | 1 << 12 | 1 << 14);
                        }
                        // The mask registers, and what it adds to the vector registers.
                        (0xd, 0) => entry.eax &= !(7 << 5),
                        _ => (),
                    }
                }
                if self.without_pcid {
                    match (entry.function, entry.index) {
                        (1, _) => entry.ecx &= !(1 << 17),
                        (7, 0) => entry.ebx &= !(1 << 10),
                        _ => (),
                    }
                }
                if self.without_deadline && entry.function == 1 {
                    entry.ecx &= !(1 << 24);
                }
                if self.without_steal_time && entry.function == 0x4000_0001 {
                    entry.eax &= !(1 << 5);
                }
            }
            if throws_out {
                own.speak_as_hyperv();
            }
            vcpu.set_cpuid(&mut own)?;
            start_state(vcpu, n)?;
            counted &= vcpu.count(&self.count);
        }
        // Each vCPU's CPUID is set by now, and one says it for all of them.
        let sends = first.send_by_exits();

        let (typed, shows) = match &mut self.terminal {
            Some(Terminal { typed, shows }) => (Some(typed), Some(shows.as_mut() as _)),
            None => (None, None),
        };
        let text = Text {
            log: Log::after(sends.as_ref().err().map_or("", String::as_str)),
            // A line that it had begun is still to be heard.
            heard: console
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |at| at + 1),
            console,
            cpus: BTreeMap::new(),
            watcher: self.watcher.as_mut(),
            listener: self.listener.as_mut(),
            shows,
        };
        let store = store
            .map(|(file, len)| Stored::new(file, len, self.disk_takes))
            .transpose()?;
        if let Some(store) = &store {
            store.rung_by(&vm)?;
        }
        let common = Common {
            store,
            vm,
            arm_cpus: self.cpus,
            low,
            run_size,
            stop: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            stands: Stop::default(),
            keeps_out: self.keeps_out,
            stays_out: AtomicBool::new(false),
            serial: Mutex::new(serial),
            text: Mutex::new(text),
            faults: AtomicU64::new(0),
            asleep: AtomicU64::new(0),
            end: Mutex::new(None),
            ended: Condvar::new(),
            ready: OnceLock::new(),
            wider: AtomicBool::new(false),
            parked: Mutex::default(),
            exits: vcpus.iter().filter_map(Fd::counts).collect(),
            counters: counted.then_some(self.count.len()),
            turns: Turns::new(vcpus.len() as u32),
        };
        let ticks = |seconds: i64| seconds.wrapping_mul(tsc_hz as i64).cast_unsigned();
        let mut sleep = self.host_sleeps.map(|(after, by)| (after, ticks(by)));
        let started = Instant::now();
        let (how, wider) = run_all(
            &common,
            &vcpus,
            self.limit,
            self.look.as_mut(),
            (self.suspend, self.is_there.as_mut()),
            &mut sleep,
            (self.forgets, typed),
        );
        self.host_sleeps = self.host_sleeps.filter(|_| sleep.is_some());
        let took = started.elapsed();
        let ran = common.ready.get().map_or(Duration::ZERO, Instant::elapsed);
        common.take_log();
        let state = (how == End::Suspended).then(|| common.state());
        let shared = common.low.shared();
        let [level, raised] = [&shared.level, &shared.raised]
            .map(|words| std::array::from_fn(|word| words[word].load(SeqCst)));
        let text = common
            .text
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let serial = common
            .serial
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let (word, bit) = (SERIAL_SPI as usize / 64, SERIAL_SPI % 64);
        let [high, rose] = [level, raised].map(|lines| lines[word] >> bit & 1);
        let port = format!(
            "the serial port: {serial}; the monitor is shown a line of {high}, and {rose} for a rise that it hasn't taken over\n"
        );
        let saved = match state {
            None => None,
            Some(None) => return Err(Error::new("the monitor shows no state of the machine")),
            Some(Some(state)) => Some(Saved {
                state,
                console: text.console.clone(),
                own: Some(Parts {
                    ram,
                    firmware,
                    level,
                    raised,
                    serial,
                }),
            }),
        };
        let string = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
        let mut log = string(text.log.bytes);
        // The monitor doesn't know what the disk did.
        let longest = common
            .store
            .as_ref()
            .map_or(Duration::ZERO, Stored::longest);
        if longest > SLOW {
            let _ = writeln!(
                log,
                "run-vm: one read of the translation file took {longest:?}"
            );
        }
        if let Some(late) = common.store.as_ref().and_then(|stored| stored.late.told()) {
            let _ = writeln!(log, "run-vm: {late}");
        }
        let code = match (self.small_own_pages, vcpus.first()) {
            (Some(_), Some(vcpu)) => Some(common.low.code(vcpu.sregs()?.cr3)),
            _ => None,
        };
        let outcome = Outcome {
            code,
            timeline: timeline(&log)
                .and_then(|(at, len)| common.low.copy(at, len))
                .unwrap_or_default(),
            cpus: match how {
                End::Off | End::Reset | End::Suspended | End::Fits => String::new(),
                _ => {
                    text.cpus.into_values().collect::<String>() + &port + sends.unwrap_or_default()
                }
            },
            end: how,
            log,
            console: string(text.console),
            took,
            ran,
            waits: (
                common.faults.load(SeqCst),
                Duration::from_micros(common.asleep.load(SeqCst)),
            ),
            saved,
        };
        Ok((outcome, wider))
    }

    fn firmware(&self) -> Span {
        Span {
            at: self.firmware.0,
            len: (self.firmware.1.len() as u64).next_multiple_of(64 << 10),
        }
    }

    fn firmwares(&self) -> Result<Memory, Error> {
        let firmware = Memory::new(self.firmware().len.max(PAGE))?;
        firmware.put(0, &self.firmware.1)?;
        Ok(firmware)
    }

    /// The monitor's memory, filled for the start.
    /// `stored` is the length of the translation file, if there is one.
    fn monitors(
        &self,
        tsc_hz: u64,
        (own_cpus, waits_inside): (u32, bool),
        stored: Option<u64>,
        from: Option<&Saved>,
    ) -> Result<Memory, Error> {
        let of = |len| Span { at: 0, len };
        let state = from.map_or(0, |saved| saved.state.len() as u64);
        let boot = Boot {
            cpus: self.cpus,
            cpu_numbers: self.cpu_numbers,
            midr: self.midr,
            heap: of(self.heap),
            cache: of(self.cache),
            state: of(state.next_multiple_of(PAGE)),
            ram: self.ram,
            arm_entry: self.arm_entry,
            arm_x0: self.arm_x0,
            tsc_hz,
            apic_hz: kvm::APIC_HZ,
            store_len: stored.unwrap_or(0),
            firmware: self.firmware(),
            engine: self.engine,
            own_cpus,
            mwait_leaves: (!waits_inside).into(),
            looks_only: self.looks_only.into(),
            wide: match self.wide {
                Wide::Never => 0,
                Wide::WhenAsked => abi::MAY_WIDEN,
                Wide::Always => abi::WIDE,
                Wide::Second => abi::WIDE_SECOND,
            },
            ..Boot::default()
        };
        let (boot, end) = start::place(&self.monitor, &boot)?;
        let low = match self.small_own_pages {
            None => Memory::new(end)?,
            Some(true) => Memory::with(end, libc::MADV_NOHUGEPAGE)?,
            Some(false) => Memory::with(end, libc::MADV_HUGEPAGE)?,
        };
        start::fill(&self.monitor, &boot, |at, bytes| low.put(at, bytes))?;
        if let Some(saved) = from {
            low.put(boot.state.at, &saved.state)?;
        }
        if let Some(own) = from.and_then(|saved| saved.own.as_ref()) {
            let shared = low.shared();
            for (to, own) in [(&shared.level, own.level), (&shared.raised, own.raised)] {
                for (word, value) in to.iter().zip(own) {
                    word.store(value, SeqCst);
                }
            }
        }
        Ok(low)
    }

    /// The ARM system's memory, filled for the start.
    fn memory(&self) -> Result<Memory, Error> {
        let pages = if self.small_pages {
            libc::MADV_NOHUGEPAGE
        } else {
            libc::MADV_HUGEPAGE
        };
        let ram = Memory::with(self.ram.len, pages)?;
        for (at, bytes) in &self.load {
            let offset = at.checked_sub(self.ram.at);
            ram.put(
                offset.ok_or_else(|| Error::new(format!("no RAM at {at:#x}")))?,
                bytes,
            )?;
        }
        Ok(ram)
    }
}

/// Where the monitor's log says that the timeline is, and its length.
fn timeline(log: &str) -> Option<(u64, u64)> {
    let (_, said) = log.split_once("counts: timeline at 0x")?;
    let (at, rest) = said.split_once(", ")?;
    let (len, _) = rest.split_once(' ')?;
    Some((u64::from_str_radix(at, 16).ok()?, len.parse().ok()?))
}

/// The translation file, and its length.
fn open(path: &Path, len: u64) -> Result<(File, u64), Error> {
    let told = |error| Error::new(format!("{}: {error}", path.display()));
    let mut options = File::options();
    // It holds the ARM system's code, translated, so it is the user's alone.
    options.read(true).write(true).create(true).mode(0o600);
    let file = options.open(path).map_err(told)?;
    let had = file.metadata().map_err(told)?.len();
    let len = had.next_multiple_of(PAGE).max(len);
    file.set_len(len).map_err(told)?;
    Ok((file, len))
}

/// What this vCPU's CPUID says beyond KVM's own: its number, and the timer mode that KVM names
/// apart.
fn own_cpuid(entry: &mut CpuidEntry, number: u32, cpus: u32) {
    match entry.function {
        1 => {
            entry.ebx = entry.ebx & 0xffff | number << 24 | cpus.next_power_of_two() << 16;
            entry.ecx |= 1 << 21 | 1 << 24 | 1 << 31;
        }
        0xb | 0x1f => entry.edx = number,
        _ => (),
    }
}

/// The registers `abi` promises at the first instruction.
fn start_state(vcpu: &Fd, number: u32) -> Result<(), Error> {
    let mut s = vcpu.sregs()?;
    let flat = Segment {
        limit: u32::MAX,
        present: 1,
        s: 1,
        g: 1,
        ..Segment::default()
    };
    s.cs = Segment {
        selector: 8,
        kind: 0xb,
        l: 1,
        ..flat
    };
    for data in [&mut s.ds, &mut s.es, &mut s.fs, &mut s.gs, &mut s.ss] {
        *data = Segment {
            selector: 0x10,
            kind: 3,
            db: 1,
            ..flat
        };
    }
    s.tr = Segment {
        limit: 0x67,
        kind: 0xb,
        present: 1,
        ..Segment::default()
    };
    s.ldt = Segment {
        unusable: 1,
        ..Segment::default()
    };
    s.cr0 = 1 << 31 | 1 << 5 | 1 << 4 | 1;
    s.cr3 = TABLES;
    s.cr4 = 1 << 10 | 1 << 9 | 1 << 5;
    s.efer = 1 << 11 | 1 << 10 | 1 << 8;
    vcpu.set_sregs(&mut s)?;
    let start = Regs {
        rip: IMAGE,
        rdi: BOOT,
        rsi: u64::from(number),
        rflags: 2,
        ..Regs::default()
    };
    vcpu.set_regs(start)?;
    vcpu.set_runnable()
}

/// Runs every vCPU on a thread of its own until something ends the machine or the limit passes. And whether it is suspended only to go on as a
/// wide one.
fn run_all(
    common: &Common,
    vcpus: &[Fd],
    limit: Duration,
    mut look: Option<&mut (Duration, Look)>,
    (mut suspend, mut is_there): (Option<Duration>, Option<&mut IsThere>),
    sleep: &mut Option<(Duration, u64)>,
    (forgets, typed): (Option<Duration>, Option<&mut Receiver<Vec<u8>>>),
) -> (End, bool) {
    extern "C" fn nothing(_: libc::c_int) {}
    let signal = libc::SIGRTMIN();
    // SAFETY: all zero is a valid value of this structure: no flags, so that a signal ends a call.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = nothing as extern "C" fn(libc::c_int) as usize;
    // SAFETY: the handler does nothing, which is safe at any point.
    unsafe { libc::sigaction(signal, &raw const action, std::ptr::null_mut()) };

    let interrupt_all = || {
        for thread in &common.turns.threads {
            let to = thread.load(SeqCst);
            if to != 0 {
                interrupt(to);
            }
        }
    };
    std::thread::scope(|scope| {
        // They run before the vCPUs do, as the monitor's start waits for them, and end behind them.
        if let Some(stored) = &common.store {
            scope.spawn(move || {
                if !stored.save(&common.low, &common.gone) {
                    let what = "the monitor's list for the translation file is none";
                    common.end(End::Broken(what.to_owned()));
                }
            });
            for _ in 0..DISK_READS {
                scope.spawn(move || stored.read_slowly());
            }
            if stored.has_to_watch() {
                scope.spawn(move || stored.watch_ahead());
            }
        }
        let (mut threads, mut tasks) = (Vec::new(), Vec::new());
        for (n, vcpu) in (0..).zip(vcpus) {
            let task = Arc::new(AtomicU32::new(0));
            tasks.push(task.clone());
            let thread = scope.spawn(move || {
                // SAFETY: asks for this thread's number.
                task.store(unsafe { libc::gettid() } as u32, SeqCst);
                // SAFETY: asks for this thread's own name.
                common.turns.threads[n as usize]
                    .store(unsafe { libc::pthread_self() } as u64, SeqCst);
                if let Err(e) = run_one(common, n, vcpu) {
                    common.end(End::Broken(format!("vCPU {n}: {e}")));
                }
                common.faults.fetch_add(faults(), SeqCst);
                common.turns.threads[n as usize].store(0, SeqCst);
            });
            threads.push(thread);
        }
        if let Some(every) = forgets {
            let tasks = tasks.clone();
            scope.spawn(move || forget(common, &tasks, every));
        }
        if let Some(typed) = typed {
            scope.spawn(move || {
                Terminal::types(typed, &common.stop, |bytes| {
                    Control(Devices::Own(common.devices(None))).send(bytes)
                });
            });
        }
        if let Some((cpu, long)) = common.keeps_out {
            scope.spawn(move || {
                while !common.stop.load(SeqCst) {
                    std::thread::sleep(2 * long);
                    common.stays_out.store(true, SeqCst);
                    let to = common.turns.threads[cpu as usize].load(SeqCst);
                    if to != 0 {
                        interrupt(to);
                    }
                }
            });
        }
        let started = Instant::now();
        let mut panicked = None;
        let end = loop {
            let put_off = tasks.iter().map(|task| put_off(task.load(SeqCst))).sum();
            let left = left(limit, started.elapsed(), put_off);
            let is_due =
                |(after, _): &mut _| common.ready.get().is_some_and(|at| at.elapsed() >= *after);
            if let Some((_, by)) = sleep.take_if(is_due) {
                let is_over = || lock(&common.end).is_some();
                if let Err(e) = common.stands.sleep(vcpus, by, interrupt_all, is_over) {
                    common.end(End::Broken(e.to_string()));
                }
            }
            let wait = look.as_ref().map_or(left, |(every, _)| left.min(*every));
            let wait = sleep.map_or(wait, |(after, _)| wait.min(after));
            let is_wider = || common.wider.load(SeqCst);
            let is_ready = common.ready.get();
            let suspends = suspend.zip(is_ready);
            let suspends = suspends.map(|(after, since)| after.saturating_sub(since.elapsed()));
            let is_first = suspends.is_some_and(|after| after < wait);
            let wait = suspends.map_or(wait, |after| wait.min(after));
            // Until it is ready there is nothing to wait for but that.
            let becomes =
                || suspend.is_some() && is_ready.is_none() && common.ready.get().is_some();
            if let Some(end) = common.wait(wait, || becomes() || is_wider()) {
                break (end, false);
            }
            if is_wider() {
                common.suspend(vcpus.len() as u32, None);
                let end = common.wait(Duration::ZERO, || false);
                let end = end.unwrap_or_else(|| End::Broken("no wide machine".to_owned()));
                break (end.clone(), end == End::Suspended);
            }
            if becomes() {
                continue;
            }
            if is_first {
                panicked = common.suspend(vcpus.len() as u32, is_there.as_deref_mut());
                suspend = is_ready.map(|since| since.elapsed() + TRIES);
                continue;
            }
            match &mut look {
                Some((_, look)) if wait < left => {
                    panicked = common.look(vcpus.len() as u32, look);
                }
                // It may have been put off since.
                _ if left == Duration::ZERO => break (End::Late, false),
                _ => {}
            }
        };
        common.stop.store(true, SeqCst);
        // A signal that arrives between a thread's look at `stop` and its next KVM_RUN is lost, so
        // it is sent until the thread has gone.
        for (id, thread) in common.turns.threads.iter().zip(threads) {
            while !thread.is_finished() {
                let to = id.load(SeqCst);
                if to != 0 {
                    interrupt(to);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        common.gone.store(true, SeqCst);
        if let Some(stored) = &common.store {
            stored.end();
        }
        if let Some(panic) = panicked {
            resume_unwind(panic);
        }
        end
    })
}

/// How often this thread has waited for a disk as it touched memory.
fn faults() -> u64 {
    // SAFETY: all zero is a valid value of this structure.
    let mut used: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: it writes there and nowhere else.
    let done = unsafe { libc::getrusage(libc::RUSAGE_THREAD, &raw mut used) };
    if done == 0 { used.ru_majflt as u64 } else { 0 }
}

/// Has the host give up what it has of the translation file, so often until the machine ends, and looks how long vCPUs sleep in a way that
/// no signal ends, as somebody who waits for a disk does.
fn forget(common: &Common, tasks: &[Arc<AtomicU32>], every: Duration) {
    const LOOK: Duration = Duration::from_millis(2);
    let mut since = Instant::now();
    let mut last = Instant::now();
    while !common.stop.load(SeqCst) {
        std::thread::sleep(LOOK);
        let took = last.elapsed().as_micros() as u64;
        last = Instant::now();
        let asleep = tasks.iter().filter(|task| {
            let stat =
                std::fs::read_to_string(format!("/proc/self/task/{}/stat", task.load(SeqCst)));
            stat.is_ok_and(|stat| {
                stat.rsplit(") ")
                    .next()
                    .is_some_and(|rest| rest.starts_with('D'))
            })
        });
        common
            .asleep
            .fetch_add(took * asleep.count() as u64, SeqCst);
        if since.elapsed() < every {
            continue;
        }
        since = Instant::now();
        if let Some(stored) = &common.store {
            stored.forget();
        }
    }
}

/// How much of `limit` is left for a machine that has run for `elapsed`, if its vCPUs were `put_off` for so long together.
/// They mostly wait for each other, so all of that counts, up to nine tenths of the time and [`PUT_OFF`]: where there are many more vCPUs than CPUs, most of
/// them wait for one all the time, whether the guest gets on or not.
fn left(limit: Duration, elapsed: Duration, put_off: Duration) -> Duration {
    let own = elapsed
        .saturating_sub(put_off.min(PUT_OFF))
        .max(elapsed / 10);
    limit.saturating_sub(own)
}

/// For how long the host had no CPU for one of our threads that wanted to run, as far as it tells.
fn put_off(task: u32) -> Duration {
    ran_and_put_off(task)[1]
}

/// For how long one of our threads had a CPU, and for how long it wanted one.
fn ran_and_put_off(task: u32) -> [Duration; 2] {
    let told = std::fs::read_to_string(format!("/proc/self/task/{task}/schedstat"));
    let told = told.unwrap_or_default();
    let mut times = told.split(' ').map(|time| time.parse().unwrap_or(0));
    std::array::from_fn(|_| Duration::from_nanos(times.next().unwrap_or(0)))
}

fn run_one(common: &Common, number: u32, vcpu: &Fd) -> Result<(), Error> {
    let size = common.run_size;
    let access = libc::PROT_READ | libc::PROT_WRITE;
    // SAFETY: a new mapping of the vCPU's shared pages.
    let page = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            access,
            libc::MAP_SHARED,
            vcpu.raw(),
            0,
        )
    };
    if page == libc::MAP_FAILED {
        return Err(Error::new(format!(
            "mapping a vCPU: {}",
            io::Error::last_os_error()
        )));
    }
    let result = run_loop(common, number, vcpu, page.cast());
    // SAFETY: the mapping is the one made above, and `run_loop` is done with it.
    unsafe { libc::munmap(page, size) };
    let state = registers(number, vcpu)?;
    // SAFETY: asks for this thread's number.
    let [ran, put_off] = ran_and_put_off(unsafe { libc::gettid() } as u32);
    let state =
        format!("{state}vCPU {number}: on a CPU for {ran:.1?}, without one for {put_off:.1?}\n");
    lock(&common.text).cpus.insert(number, state);
    result
}

/// A trial: each instruction of a part of a case, by its address.
struct Steps {
    part: Option<String>,
    line: String,
    is_in: bool,
    left: usize,
    all: Vec<u8>,
    /// Where a fault and a call of ring 3 lead.
    at: [u64; 2],
    pages: BTreeMap<u64, *const u8>,
    last: [u64; 5],
}

impl Steps {
    /// Bytes of the machine's own memory at a linear address.
    fn byte(&mut self, low: &Memory, vcpu: &Fd, va: u64) -> u8 {
        let page = self.pages.entry(va >> 12).or_insert_with(|| {
            let mut of = [va & !0xfff, 0, 0];
            // SAFETY: KVM_TRANSLATE has 24 bytes.
            unsafe { libc::ioctl(vcpu.raw(), 0xc018_ae85_u32 as libc::Ioctl, of.as_mut_ptr()) };
            if of[2] & 0xff == 0 || of[1] + 0x1000 > low.len as u64 {
                std::ptr::null()
            } else {
                low.host.as_ptr().wrapping_add(of[1] as usize)
            }
        });
        if page.is_null() {
            return 0;
        }
        // SAFETY: inside the mapping.
        unsafe { page.add((va & 0xfff) as usize).read_volatile() }
    }

    fn word(&mut self, low: &Memory, vcpu: &Fd, va: u64) -> u64 {
        u64::from_le_bytes(std::array::from_fn(|n| self.byte(low, vcpu, va + n as u64)))
    }

    fn vectors(&mut self, low: &Memory, vcpu: &Fd) {
        let idt = vcpu.sregs().map_or(0, |sregs| sregs.idt.base);
        let [a, b] = [0, 8].map(|n| self.word(low, vcpu, idt + 14 * 16 + n));
        self.at[0] = a & 0xffff | a >> 48 << 16 | b << 32;
        let mut msrs = [1_u64, 0xc000_0082, 0];
        // SAFETY: KVM_GET_MSRS for one.
        unsafe {
            libc::ioctl(
                vcpu.raw(),
                0xc008_ae88_u32 as libc::Ioctl,
                msrs.as_mut_ptr(),
            )
        };
        self.at[1] = msrs[2];
    }

    fn new() -> Steps {
        Steps {
            part: std::env::var("STEPS").ok(),
            line: String::new(),
            is_in: false,
            left: 0,
            all: Vec::new(),
            at: [0; 2],
            pages: BTreeMap::new(),
            last: [0; 5],
        }
    }

    fn hears(&mut self, low: &Memory, vcpu: &Fd, byte: u8) {
        if self.part.is_none() {
            return;
        }
        if byte != b'\n' {
            self.line.push(byte as char);
            return;
        }
        let line = std::mem::take(&mut self.line);
        if let Some(name) = line.trim().strip_prefix("begin ") {
            self.is_in = self.part.as_deref() == Some(name);
        }
        let at = std::env::var("STEPS_AT").unwrap_or("turn ".to_owned());
        if self.is_in && line.trim().starts_with(at.trim()) {
            self.part = None;
            let n = std::env::var("STEPS_N").ok();
            self.left = n.and_then(|n| n.parse().ok()).unwrap_or(60_000);
            self.vectors(low, vcpu);
            self.set(vcpu, [3, 0]);
        }
    }

    fn take(&mut self, low: &Memory, vcpu: &Fd, pc: u64) {
        self.all.extend(pc.to_le_bytes());
        self.left = self.left.saturating_sub(1);
        if self.left == 0 {
            self.set(vcpu, [0, 0]);
            let to = std::env::var("STEPS_TO").unwrap_or("steps.bin".to_owned());
            std::fs::write(&to, &self.all).unwrap_or_else(|e| eprintln!("{to}: {e}"));
            return;
        }
        // What loads the flags ends the steps, so the next place is said beside.
        let bytes: [u8; 3] = std::array::from_fn(|n| self.byte(low, vcpu, pc + n as u64));
        let to = match bytes {
            [0x48, 0xcf, _] => {
                let rsp = vcpu.regs().map_or(0, |regs| regs.rsp);
                self.pages.remove(&(rsp >> 12));
                self.word(low, vcpu, rsp)
            }
            [0x48, 0x0f, 0x07] => vcpu.regs().map_or(0, |regs| regs.rcx),
            [0x9d, ..] => pc + 1,
            _ => 0,
        };
        self.set(vcpu, [3 | pc << 32, to]);
    }

    fn set(&mut self, vcpu: &Fd, [control, to]: [u64; 2]) {
        let pc32 = control >> 32;
        let mut debug = [0_u64; 9];
        debug[0] = control & 3;
        if control & 3 != 0 {
            // Places to stop at, but for the one that is next.
            for (n, at) in [self.at[0], self.at[1], to].into_iter().enumerate() {
                if at != 0 && at & 0xffff_ffff != pc32 {
                    debug[1 + n] = at;
                    debug[8] |= 3 << (2 * n);
                }
            }
            debug[0] |= 0x2_0000;
        }
        let now = [debug[0], debug[1], debug[2], debug[3], debug[8]];
        if now == self.last {
            return;
        }
        self.last = now;
        // SAFETY: KVM_SET_GUEST_DEBUG reads so many bytes.
        let done = unsafe { libc::ioctl(vcpu.raw(), 0x4048_ae9b, debug.as_mut_ptr()) };
        if done < 0 {
            eprintln!("KVM_SET_GUEST_DEBUG: {}", io::Error::last_os_error());
        }
    }
}

fn run_loop(common: &Common, number: u32, vcpu: &Fd, page: *mut u8) -> Result<(), Error> {
    let run = page.cast::<Run>();
    let mut heard = 0;
    let mut steps = Steps::new();
    while !common.stop.load(SeqCst) {
        common.turns.answer(number, vcpu, &mut heard);
        common.stands.wait(|| common.stop.load(SeqCst));
        if let Some((cpu, long)) = common.keeps_out
            && cpu == number
            && common.stays_out.swap(false, SeqCst)
        {
            std::thread::sleep(long);
        }
        // SAFETY: a plain call on a vCPU that only this thread runs.
        let answer = unsafe { libc::ioctl(vcpu.raw(), kvm::RUN as libc::Ioctl, 0) };
        if answer < 0 {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR | libc::EAGAIN) => continue,
                _ => return Err(Error::new(format!("KVM_RUN: {error}"))),
            }
        }
        // SAFETY: the kernel has written the page's head, and writes it no more until the next run.
        let state = unsafe { run.read_volatile() };
        match state.reason {
            4 => {
                // SAFETY: the address in this kind of exit.
                let pc = unsafe { page.add(40).cast::<u64>().read_volatile() };
                steps.take(&common.low, vcpu, pc);
            }
            kvm::EXIT_IO => {
                let io = state.io();
                // SAFETY: KVM says where in its pages the value is.
                let value = unsafe { page.add(io.offset) };
                // SAFETY: as above; the value has at least as many bytes as `size`, and four are
                // read only then.
                let value = (io.size == 4).then(|| unsafe { value.cast::<u32>().read_unaligned() });
                match (io.out && io.port == abi::PORT, value) {
                    (true, Some(value)) => call(common, number, value),
                    _ => common.end(End::Broken(format!("port {:#x} touched", io.port))),
                }
            }
            kvm::EXIT_MMIO if number >= common.arm_cpus => {
                let at = state.mmio().at;
                let what = format!("the monitor's own vCPU went to a device, at {at:#x}");
                common.end(End::Broken(what));
            }
            kvm::EXIT_MMIO => {
                let m = state.mmio();
                let answer = device(common, vcpu, m.at, m.write.then_some(m.data))?;
                if m.write && m.at == LOW_BASE + SERIAL {
                    steps.hears(&common.low, vcpu, m.data as u8);
                }
                if !m.write {
                    // SAFETY: the value's place in this kind of exit.
                    let data = unsafe { page.add(40) };
                    // SAFETY: the kernel reads the first `len` of these eight bytes.
                    unsafe { data.cast::<u64>().write_volatile(answer) };
                }
            }
            kvm::EXIT_INTR => (),
            kvm::EXIT_FAIL_ENTRY => {
                let [reason, cpu, ..] = state.words;
                // By the table of VM-instruction errors in Intel's manual. AMD's CPUs give none.
                let why = match reason {
                    7 => " (on Intel: a control field is invalid, and KVM alone sets those)",
                    8 => " (on Intel: the host's own state is invalid)",
                    _ => "",
                };
                common.end(End::Broken(format!(
                    "the host's CPU {} refused to enter the guest on vCPU {number}, with reason {reason:#x}{why}: KVM's exit 9",
                    cpu as u32
                )));
            }
            other => {
                let words = &state.words[..4];
                common.end(End::Broken(format!("KVM's exit {other}, {words:x?}")));
            }
        }
    }
    Ok(())
}

fn call(common: &Common, number: u32, value: u32) {
    match Asked::of(value) {
        Asked::Log => common.take_log(),
        Asked::Ready => {
            common.ready.get_or_init(Instant::now);
            common.changed();
        }
        Asked::Wider => {
            common.wider.store(true, SeqCst);
            common.changed();
        }
        Asked::Parked => {
            let Some(of) = common.registers(number).map(|registers| registers.parked) else {
                let what = format!("vCPU {number} is parked and shows no registers");
                return common.end(End::Broken(what));
            };
            // One that is late for the last park calls again for this one.
            let mut parked = lock(&common.parked);
            if parked.0 == of {
                parked.1 += 1;
            }
            drop(parked);
            common.changed();
            while common.low.shared().park.load(SeqCst) == of && !common.stop.load(SeqCst) {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
        Asked::Read { place, count } => {
            let stored = common.store.as_ref();
            if !stored.is_some_and(|stored| stored.read(&common.low, place, count)) {
                common.end(End::Broken(format!("no reads at the places of {value:#x}")));
            }
        }
        // The host takes that call where there is a file.
        Asked::Save => common.end(End::Broken("a list for no translation file".to_owned())),
        Asked::Ends(end) => common.end(end),
    }
}

/// An access outside of memory: `value` is what is written, the result what is read.
fn device(common: &Common, vcpu: &Fd, at: u64, value: Option<u64>) -> Result<u64, Error> {
    /// No register of the serial port. It reads as any other, but late: for `bare`'s case `late`.
    const LATE: u64 = 0xf00;
    let offset = at.wrapping_sub(LOW_BASE + SERIAL);
    if offset >= SERIAL_LEN {
        let what = value.map_or("read".to_owned(), |v| format!("written: {v:#x}"));
        let arm = at.wrapping_sub(LOW_BASE);
        common.end(End::Broken(format!(
            "no device is at {at:#x}, ARM's {arm:#x} ({what})"
        )));
        return Ok(0);
    }
    let devices = common.devices(Some(vcpu));
    let Some(value) = value else {
        if offset == LATE {
            std::thread::sleep(Duration::from_millis(200));
        }
        return Ok(devices.serial(|serial| serial.read(offset))?.into());
    };
    if let Some(byte) = devices.serial(|serial| serial.write(offset, value as u32))? {
        common.sent(vcpu, byte);
    }
    Ok(0)
}

fn registers(number: u32, vcpu: &Fd) -> Result<String, Error> {
    let (r, s) = (vcpu.regs()?, vcpu.sregs()?);
    let mut text = String::new();
    // Writing to a string does not fail.
    let _ = writeln!(
        text,
        "vCPU {number}: {r:x?} cs {:x} cr2 {:x} cr3 {:x}",
        s.cs.selector, s.cr2, s.cr3
    );
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wide machine's monitor has the state of the one before behind its own memory, whose length is no multiple of a large page then. It ran from
    /// pages of 4 KiB, a tenth slower.
    #[test]
    fn memory_of_any_length_begins_at_a_large_page_so_that_the_machine_gets_those()
    -> Result<(), Error> {
        for len in [PAGE, 2 * MIB, 138 * MIB, 138 * MIB + 2 * PAGE] {
            // Several, as one may lie there by chance.
            for _ in 0..3 {
                let memory = Memory::new(len)?;
                assert!(
                    (memory.host.as_ptr() as u64).is_multiple_of(2 * MIB),
                    "{len:#x}"
                );
                memory.put(len - 8, &7_u64.to_le_bytes())?;
            }
        }
        Ok(())
    }

    #[test]
    fn the_monitors_code_is_counted_by_the_pages_that_lead_to_it() -> Result<(), Error> {
        const NO_EXECUTE: u64 = 1 << 63;
        let low = Memory::new(6 * PAGE)?;
        let lead = |table: u64, slot: u64, entry: u64| {
            low.put(table * PAGE + 8 * slot, &(entry | 1).to_le_bytes())
        };
        // Table 0 is the top one. One of the monitor's slots and one of the ARM system's lead to the same.
        lead(0, abi::MONITOR_SLOTS.start, PAGE)?;
        lead(0, 0, PAGE)?;
        lead(1, 384, 2 * PAGE)?;
        for (slot, bits) in [(0, 0), (1, 0), (2, 0), (3, NO_EXECUTE)] {
            lead(2, slot, 1 << 40 | 1 << 7 | bits)?;
        }
        lead(2, 9, 3 * PAGE)?;
        for (slot, bits) in [(0, 0), (1, 0), (2, NO_EXECUTE)] {
            lead(3, slot, 1 << 40 | bits)?;
        }
        // The number of an address space is in the low bits.
        assert_eq!(low.code(5), [6 * MIB, 2 * PAGE]);
        Ok(())
    }

    #[test]
    fn a_monitor_of_another_version_is_refused_by_name() {
        let told = |version: u32| {
            let mut file = vec![0; 4096];
            file[8..16].copy_from_slice(&abi::MAGIC.to_le_bytes());
            file[16..20].copy_from_slice(&version.to_le_bytes());
            file[24..32].copy_from_slice(&4096_u64.to_le_bytes());
            let memory = Machine::new(file).monitors(1, (0, true), None, None);
            memory.err().map(|error| error.to_string())
        };
        let (own, other) = (abi::VERSION, abi::VERSION - 1);
        assert_eq!(told(own), None);
        let expected = format!(
            "this monitor speaks version {other} and its starter {own}: build both from one commit"
        );
        assert_eq!(told(other), Some(expected));
    }

    #[test]
    fn time_without_a_cpu_does_not_count_but_every_machine_ends() {
        let s = Duration::from_secs;
        assert_eq!(left(s(10), s(4), s(0)), s(6));
        assert_eq!(left(s(10), s(13), s(5)), s(2));
        assert_eq!(left(s(10), s(10), s(0)), s(0));
        // Four that wait at the same time.
        assert_eq!(left(s(10), s(50), s(200)), s(5));
        assert_eq!(left(s(10), s(100), s(400)), s(0));
        // 63 on four CPUs, which wait for one nearly always. A test is ended after 600 s.
        assert_eq!(left(HANGS, s(539), s(31_000)), s(1));
        assert_eq!(left(HANGS, s(540), s(31_000)), s(0));
    }

    /// Keeps the thread that calls this to the first CPU that it may run on.
    fn stay_on_one_cpu() {
        // SAFETY: all zeros are a set without a CPU.
        let mut cpus: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        let size = size_of_val(&cpus);
        // SAFETY: writes the set, which is that large.
        assert_eq!(unsafe { libc::sched_getaffinity(0, size, &mut cpus) }, 0);
        // SAFETY: looks at a CPU that a set has room for.
        let may_run = |cpu: &usize| unsafe { libc::CPU_ISSET(*cpu, &cpus) };
        let first = (0..libc::CPU_SETSIZE as usize).find(may_run).unwrap();
        // SAFETY: as above.
        let mut one: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        // SAFETY: a CPU that a set has room for.
        unsafe { libc::CPU_SET(first, &mut one) };
        // SAFETY: reads the set, which is that large.
        assert_eq!(unsafe { libc::sched_setaffinity(0, size, &one) }, 0);
    }

    #[test]
    fn a_thread_that_shares_its_cpu_is_put_off() {
        // SAFETY: asks for this thread's number.
        let task = unsafe { libc::gettid() } as u32;
        // With more threads than CPUs on all of them, it may be the others that wait.
        stay_on_one_cpu();
        let before = put_off(task);
        let end = Instant::now() + Duration::from_millis(100);
        std::thread::scope(|scope| {
            // It has the same CPU, as its parent has.
            scope.spawn(|| while Instant::now() < end {});
            while Instant::now() < end {}
        });
        assert!(put_off(task) > before);
    }
}
