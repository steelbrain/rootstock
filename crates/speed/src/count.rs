//! The CPU's counters, by Linux's `perf_event_open`: this process's own instructions and cycles, and the
//! places where cycles went. A system that forbids them gives none.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

/// `PERF_COUNT_HW_CPU_CYCLES` and `PERF_COUNT_HW_INSTRUCTIONS`.
pub(crate) const CYCLES: u64 = 0;
pub(crate) const INSTRUCTIONS: u64 = 1;

/// The thread that asks, where the number of a process is wanted.
pub(crate) const THIS: u32 = 0;

/// `struct perf_event_attr`, as far as its version 5 goes.
#[derive(Default)]
#[repr(C)]
struct Attributes {
    /// `PERF_TYPE_HARDWARE` is 0.
    kind: u32,
    size: u32,
    config: u64,
    period: u64,
    sample: u64,
    read: u64,
    flags: u64,
    rest: [u64; 8],
}
/// Not the kernel's part, nor a hypervisor's.
const EXCLUDE_KERNEL: u64 = 1 << 5 | 1 << 6;
/// The children that this process starts from then on, too.
const INHERIT: u64 = 1 << 1;
/// The CPU counts it all the time that the thread runs, or never: an end of the file is read then.
const PINNED: u64 = 1 << 2;
/// `PERF_FORMAT_TOTAL_TIME_ENABLED` and `PERF_FORMAT_TOTAL_TIME_RUNNING`.
const TIMES: u64 = 3;
/// `PERF_SAMPLE_IP`.
const SAMPLE_ADDRESS: u64 = 1;

fn open(process: u32, config: u64, period: u64, flags: u64) -> io::Result<File> {
    open_as(
        &Attributes {
            size: size_of::<Attributes>() as u32,
            config,
            period,
            sample: if period == 0 { 0 } else { SAMPLE_ADDRESS },
            read: TIMES,
            flags: EXCLUDE_KERNEL | flags,
            ..Attributes::default()
        },
        process,
    )
}

fn open_as(attributes: &Attributes, process: u32) -> io::Result<File> {
    // One thread, on any CPU, in no group, without flags.
    // SAFETY: the structure says its own size, and is only read.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_perf_event_open,
            ptr::from_ref(attributes),
            process,
            -1,
            -1,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, and nothing else has it.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

/// What it has counted, or nothing if the CPU did not count it all the time, as it had other things to count.
fn whole(mut file: &File) -> io::Result<Option<u64>> {
    let mut bytes = [[0; 8]; 3];
    file.read_exact(bytes.as_flattened_mut())?;
    let [count, enabled, running] = bytes.map(u64::from_ne_bytes);
    Ok((enabled == running).then_some(count))
}

/// Counts from when it was made. The least and the shares are [`least`]'s and [`times`]'s, as one of several turns may have no number.
pub(crate) struct Counter(Option<File>);

impl Counter {
    pub(crate) fn new(what: u64) -> Counter {
        Counter(open(THIS, what, 0, PINNED).ok())
    }

    /// Of this process, which does little meanwhile, and of the children it starts and waits for.
    pub(crate) fn of_children(what: u64) -> Counter {
        Counter(open(THIS, what, 0, INHERIT | PINNED).ok())
    }

    /// No number if the CPU did not count all the time.
    pub(crate) fn read(&self) -> Option<u64> {
        whole(self.0.as_ref()?).ok()?
    }
}

/// The less of two counts, of which 0 is none.
pub(crate) fn least(one: u64, other: u64) -> u64 {
    if one == 0 || other == 0 {
        one | other
    } else {
        one.min(other)
    }
}

/// How many times `other` one count is: no number if one of them is none.
pub(crate) fn times(one: u64, other: u64) -> f64 {
    if one == 0 || other == 0 {
        f64::NAN
    } else {
        one as f64 / other as f64
    }
}

/// Counts by the numbers of the CPU's maker, of this process and of the threads and processes that it starts from then
/// on. A virtual machine's ring 3 is one of them, its ring 0 is not.
pub(crate) struct Counters(Vec<File>);

impl Counters {
    pub(crate) fn of_children(events: &[u64]) -> io::Result<Counters> {
        /// `PERF_TYPE_RAW`.
        const RAW: u32 = 4;
        // A CPU with two kinds of cores has a kind of counters for each: those of the large ones.
        let large = fs::read_to_string("/sys/bus/event_source/devices/cpu_core/type");
        let kind = large.ok().and_then(|kind| kind.trim().parse().ok());
        let open = |&config: &u64| {
            let attributes = Attributes {
                kind: kind.unwrap_or(RAW),
                size: size_of::<Attributes>() as u32,
                config,
                read: TIMES,
                flags: EXCLUDE_KERNEL | INHERIT,
                ..Attributes::default()
            };
            open_as(&attributes, THIS)
        };
        events
            .iter()
            .map(open)
            .collect::<Result<_, _>>()
            .map(Counters)
    }

    /// No number for one that the CPU did not count all the time, as it had other things to count.
    pub(crate) fn read(&self) -> io::Result<Vec<f64>> {
        let read = |file| Ok(whole(file)?.map_or(f64::NAN, |count| count as f64));
        self.0.iter().map(read).collect()
    }
}

/// A branch that was taken, as the CPU recorded it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Branch {
    pub(crate) from: u64,
    pub(crate) to: u64,
}

/// Has the CPU say, at every so many events of this thread, which branch it took last. It is told of events that
/// it names exactly, so that is the event's own branch.
pub(crate) struct Branches {
    _file: File,
    /// Ends the thread that takes the records, and gives what it took.
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    taker: std::thread::JoinHandle<Vec<Branch>>,
}

impl Branches {
    pub(crate) fn new(config: u64, front_end: u64, period: u64) -> io::Result<Branches> {
        /// `PERF_SAMPLE_BRANCH_STACK`, of this process's own code, any branch.
        const BRANCH_STACK: u64 = 1 << 11;
        const ANY_OF_OURS: u64 = 1 | 1 << 3;
        /// The address is that of the instruction itself.
        const PRECISE: u64 = 2 << 15;
        let large = fs::read_to_string("/sys/bus/event_source/devices/cpu_core/type");
        let kind = large.ok().and_then(|kind| kind.trim().parse().ok());
        let mut attributes = Attributes {
            kind: kind.unwrap_or(4),
            size: size_of::<Attributes>() as u32,
            config,
            period,
            sample: SAMPLE_ADDRESS | BRANCH_STACK,
            flags: EXCLUDE_KERNEL | PRECISE,
            ..Attributes::default()
        };
        attributes.rest[1] = front_end;
        attributes.rest[3] = ANY_OF_OURS;
        let file = open_as(&attributes, THIS)?;
        let rights = libc::PROT_READ | libc::PROT_WRITE;
        // SAFETY: at an address of the system's choice, so nothing else is there.
        let page = unsafe {
            libc::mmap(
                ptr::null_mut(),
                PAGE + RECORDS,
                rights,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if page == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let page = page as usize;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ended = stop.clone();
        let taker = std::thread::spawn(move || {
            let mut taken = Vec::new();
            loop {
                let last = ended.load(Ordering::SeqCst);
                take(page, &mut taken);
                if last {
                    return taken;
                }
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
        });
        Ok(Branches {
            _file: file,
            stop,
            taker,
        })
    }

    pub(crate) fn end(self) -> Vec<Branch> {
        self.stop.store(true, Ordering::SeqCst);
        self.taker.join().unwrap_or_default()
    }
}

/// Takes the records that are new, of each the last branch.
fn take(page: usize, to: &mut Vec<Branch>) {
    /// Where the first page says how many bytes were read.
    const TAIL: usize = HEAD + 8;
    let word = |at: usize| {
        let at = (page + PAGE + at % RECORDS) as *const u64;
        // SAFETY: in the mapping, aligned, and written before the head went past it.
        unsafe { at.read_volatile() }
    };
    // SAFETY: in the first page, aligned.
    let head = unsafe { &*((page + HEAD) as *const AtomicU64) }.load(Ordering::Acquire) as usize;
    // SAFETY: the same.
    let tail = unsafe { &*((page + TAIL) as *const AtomicU64) };
    let mut at = tail.load(Ordering::Relaxed) as usize;
    while at < head {
        let header = word(at);
        // An address, how many branches, and three words of each, the last one first.
        if header as u32 == 9 && word(at + 16) > 0 {
            to.push(Branch {
                from: word(at + 24),
                to: word(at + 32),
            });
        }
        at += ((header >> 48) as usize).max(8);
    }
    tail.store(at as u64, Ordering::Release);
}

/// Bytes of records: with the page before them, what Linux lets any user have.
const RECORDS: usize = 512 << 10;
const PAGE: usize = 4096;
/// Where the first page says how many bytes of records were written.
const HEAD: usize = 1024;

/// Notes where a thread is every `period` cycles, until it has noted [`RECORDS`] / 16 places.
pub(crate) struct Sampler {
    _file: File,
    page: *mut u8,
}

impl Sampler {
    /// Of the first thread of a process.
    pub(crate) fn new(process: u32, period: u64) -> io::Result<Sampler> {
        let file = open(process, CYCLES, period, 0)?;
        let rights = libc::PROT_READ | libc::PROT_WRITE;
        let fd = file.as_raw_fd();
        // SAFETY: at an address of the system's choice, so nothing else is there.
        let page = unsafe {
            libc::mmap(
                ptr::null_mut(),
                PAGE + RECORDS,
                rights,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if page == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Sampler {
            _file: file,
            page: page.cast(),
        })
    }

    /// The addresses.
    pub(crate) fn places(&self) -> Vec<u64> {
        /// `PERF_RECORD_SAMPLE`.
        const SAMPLE: u32 = 9;
        // SAFETY: in the first page, aligned.
        let head = unsafe { &*self.page.wrapping_add(HEAD).cast::<AtomicU64>() }
            .load(Ordering::Acquire) as usize;
        let mut places = Vec::new();
        let mut at = 0;
        while at + 16 <= head.min(RECORDS) {
            // SAFETY: a record that was written, at a multiple of 8, whose first word is its header.
            let header = unsafe { self.page.wrapping_add(PAGE + at).cast::<u64>().read() };
            if header as u32 == SAMPLE {
                // SAFETY: as above; a sample's address follows.
                places.push(unsafe { self.page.wrapping_add(PAGE + at + 8).cast::<u64>().read() });
            }
            at += ((header >> 48) as usize).max(8);
        }
        places
    }
}
