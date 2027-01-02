//! The translation file as the monitor asks for it (docs/interfaces/vmm.md, section 8). What the host has in memory a vCPU's own thread copies, and
//! what it hasn't other threads read, so that no vCPU ever waits for a disk.

use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use abi::{Call, Do, ITEMS, Item};

use crate::Error;
use crate::in_memory::{Asks, InMemory};
use crate::kvm::Fd;
use crate::machine::Memory;

const PAGE: u64 = 4096;
/// Linux reads no more than some MiB for one call, whatever it names, and no less than this on any disk.
const AHEAD: u64 = 128 << 10;
/// A read has so many bytes at most.
const LONGEST: u64 = 1 << 20;
/// So many ranges are asked of the disk at once.
const MOST: usize = 128;
/// So many bytes of what it gave are kept, a page at least for each range.
const KEPT: u64 = 16 << 20;
/// So often a thread that sleeps looks whether the machine has ended.
const LOOK: i32 = 5;
/// So often a thread looks whether what was read ahead has come.
const COMES: Duration = Duration::from_millis(2);

/// What KVM wakes a thread by.
struct Bell(OwnedFd);

impl Bell {
    fn new() -> Result<Bell, Error> {
        // SAFETY: it makes a new file.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            let error = io::Error::last_os_error();
            return Err(Error::new(format!("eventfd: {error}")));
        }
        // SAFETY: the kernel just gave us this descriptor.
        Ok(Bell(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Sleeps until it has rung, or for [`LOOK`].
    fn wait(&self) {
        let mut one = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: it writes to this structure alone.
        unsafe { libc::poll(&raw mut one, 1, LOOK) };
        let mut count = [0_u8; 8];
        // SAFETY: it has room for the eight bytes. If it hasn't rung there are none.
        unsafe { libc::read(one.fd, count.as_mut_ptr().cast(), count.len()) };
    }
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The same for a vCPU's thread, which waits for nobody: whoever has it may have lost its CPU, and an answer that is late costs less.
fn lock_now<T>(of: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match of.try_lock() {
        Ok(has) => Some(has),
        Err(TryLockError::Poisoned(has)) => Some(has.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// What `Item::done` says.
const DONE: u32 = 1;
const FAILED: u32 = 2;
const LATE: u32 = 3;

pub(crate) struct Stored {
    file: File,
    host: InMemory,
    pub(crate) len: u64,
    saves: Bell,
    /// What the host didn't have in memory, the first to be asked for first.
    disk: Mutex<Disk>,
    more: Condvar,
    /// What was read ahead and may be on its way still.
    ahead: Mutex<Ahead>,
    is_ahead: Condvar,
    /// The microseconds of the longest read from the disk.
    longest: AtomicU64,
    pub(crate) late: Late,
    /// The host has nothing in memory, and a read from the disk takes so much longer.
    takes: Option<Duration>,
}

/// The calls to read of which something was late.
#[derive(Default)]
pub(crate) struct Late {
    all: AtomicU64,
    /// Of those, so many had items that follow one another in the file, as those of one part do whose memory lies in several places.
    in_pieces: AtomicU64,
    /// And of so many of these some were there and others not.
    in_part: AtomicU64,
}

impl Late {
    fn note(&self, its: &[Item]) {
        let is_late = |item: &Item| item.done.load(SeqCst) == LATE;
        if !its.iter().any(is_late) {
            return;
        }
        self.all.fetch_add(1, SeqCst);
        let pieces = its
            .windows(2)
            .filter(|two| two[0].to.checked_add(two[0].len) == Some(two[1].to));
        let mut are_late = pieces.map(|two| [is_late(&two[0]), is_late(&two[1])]);
        let is_in_part = are_late.clone().any(|[one, other]| one != other);
        self.in_pieces
            .fetch_add(u64::from(are_late.next().is_some()), SeqCst);
        self.in_part.fetch_add(u64::from(is_in_part), SeqCst);
    }

    /// What the log says of them. `None`: there were none.
    pub(crate) fn told(&self) -> Option<String> {
        let [all, in_pieces, in_part] =
            [&self.all, &self.in_pieces, &self.in_part].map(|count| count.load(SeqCst));
        (all != 0).then(|| {
            format!(
                "of the calls to read the translation file {all} found something late, {in_pieces} of them with pieces of one part, of which {in_part} had some and not all"
            )
        })
    }
}

#[derive(Default)]
struct Ahead {
    ranges: Vec<Range<u64>>,
    /// Nobody asks for any more.
    is_over: bool,
}

#[derive(Default)]
struct Disk {
    ranges: Vec<Brought>,
    /// Nobody asks for any more.
    is_over: bool,
}

/// A range of the file that comes from the disk, or has come and is kept for whoever asks again. So they get on even where the host has no memory
/// to keep the file's pages, or doesn't tell what it has. It stays when they have had it, unless the host has it by then: they may need it with
/// others, for which they ask again with all of them.
struct Brought {
    at: u64,
    len: u64,
    how: How,
}

enum How {
    Asked,
    Read,
    /// The same, and a list has written there meanwhile.
    Void,
    Here(Arc<Vec<u8>>),
    /// The same, and somebody has had it.
    Had(Arc<Vec<u8>>),
    Failed,
}

impl Brought {
    fn is_on_its_way(&self) -> bool {
        matches!(self.how, How::Asked | How::Read | How::Void)
    }
}

impl Disk {
    /// Whether the disk may be asked for one more.
    fn has_room(&self) -> bool {
        self.ranges.iter().filter(|its| its.is_on_its_way()).count() < MOST
    }

    /// Lets go of what is more than [`KEPT`]: first of what somebody has had, and then of what came first.
    fn keeps_few(&mut self) {
        let size = |its: &Brought| its.len.max(PAGE);
        let kept = self.ranges.iter().filter(|its| !its.is_on_its_way());
        let mut kept: u64 = kept.map(size).sum();
        while kept > KEPT {
            let had = |its: &Brought| matches!(its.how, How::Had(_));
            let had = self.ranges.iter().position(had);
            let Some(n) = had.or_else(|| self.ranges.iter().position(|its| !its.is_on_its_way()))
            else {
                return;
            };
            kept -= size(&self.ranges.remove(n));
        }
    }

    fn find(&self, at: u64, len: u64) -> Option<usize> {
        let mut ranges = self.ranges.iter();
        ranges.position(|its| (its.at, its.len) == (at, len))
    }

    /// What is written there now is another than what was read.
    fn written(&mut self, at: u64, len: u64) {
        self.ranges.retain_mut(|its| {
            if its.at >= at + len || at >= its.at + its.len {
                return true;
            }
            match its.how {
                How::Read => its.how = How::Void,
                How::Here(_) | How::Had(_) => return false,
                How::Asked | How::Void | How::Failed => {}
            }
            true
        });
    }
}

impl Stored {
    pub(crate) fn new(file: File, len: u64, takes: Option<Duration>) -> Result<Stored, Error> {
        // Else what a vCPU copies from the host's memory has the host read on behind it, in the vCPU's thread, which some file systems let
        // wait for the disk. The store itself says what is to be read ahead. If it fails the reads are as they were.
        // SAFETY: it touches no memory.
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
        // A read stores when it was, which waits for the file system's journal. Only the file's owner may leave that out.
        // SAFETY: it touches no memory.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags >= 0 {
            // SAFETY: as above.
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NOATIME) };
        }
        Ok(Stored {
            host: InMemory::of(&file, len)?,
            file,
            len,
            saves: Bell::new()?,
            disk: Mutex::default(),
            more: Condvar::new(),
            ahead: Mutex::default(),
            is_ahead: Condvar::new(),
            longest: AtomicU64::new(0),
            late: Late::default(),
            takes,
        })
    }

    /// Has a call of a vCPU's wake the thread that saves.
    pub(crate) fn rung_by(&self, vm: &Fd) -> Result<(), Error> {
        vm.rings(abi::PORT, Call::Save as u32, &self.saves.0)
    }

    /// Has the host give up what it has of the file in memory.
    pub(crate) fn forget(&self) {
        // What isn't on the disk yet would stay. If that fails some more stays.
        let _ = self.file.sync_data();
        // SAFETY: it touches no memory.
        unsafe { libc::posix_fadvise(self.file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    }

    /// Does the lists that the monitor gives, one after the other, until `stop`. False: the monitor's own state is wrong.
    pub(crate) fn save(&self, low: &Memory, stop: &AtomicBool) -> bool {
        let shared = low.shared();
        loop {
            let is_last = stop.load(SeqCst);
            if shared.given.load(SeqCst) != shared.saved.load(SeqCst) {
                let (at, count) = (shared.save_at.load(SeqCst), shared.save_len.load(SeqCst));
                let Some(items) = low.items(at, count).filter(|_| count <= ITEMS) else {
                    return false;
                };
                for item in items {
                    let done = self.act(low, item).map_or(FAILED, |()| DONE);
                    if self.has(item) && item.what != Do::ReadAhead as u32 {
                        lock(&self.disk).written(item.to, item.len);
                    }
                    item.done.store(done, SeqCst);
                }
                // One that was not done counts too.
                shared.saved.fetch_add(1, SeqCst);
            } else if is_last {
                return true;
            } else {
                self.saves.wait();
            }
        }
    }

    /// Whether the item is inside the file.
    fn has(&self, item: &Item) -> bool {
        let end = item.to.checked_add(item.len);
        end.is_some_and(|end| end <= self.len)
    }

    fn act(&self, low: &Memory, item: &Item) -> Option<()> {
        if !self.has(item) || !(item.to | item.len).is_multiple_of(PAGE) {
            return None;
        }
        let (at, len) = (item.to as i64, item.len as i64);
        match item.what {
            what if what == Do::Write as u32 => {
                let bytes = low.copy(item.at, item.len)?;
                self.file.write_all_at(&bytes, item.to).ok()
            }
            what if what == Do::GiveBack as u32 => {
                let how = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
                // SAFETY: it touches no memory.
                let done = unsafe { libc::fallocate(self.file.as_raw_fd(), how, at, len) };
                (done == 0).then_some(())
            }
            what if what == Do::ReadAhead as u32 => {
                let end = item.to + item.len;
                let mut starts = (item.to..end).step_by(AHEAD as usize);
                let done = starts.all(|from| self.read_ahead(&(from..end.min(from + AHEAD))));
                done.then_some(())
            }
            _ => None,
        }
    }

    /// Has the host bring these bytes into its memory, and doesn't wait until they are there.
    fn read_ahead(&self, bytes: &Range<u64>) -> bool {
        self.brings(bytes, || {
            let (at, len) = (bytes.start as i64, (bytes.end - bytes.start) as i64);
            let how = libc::POSIX_FADV_WILLNEED;
            // SAFETY: it touches no memory.
            unsafe { libc::posix_fadvise(self.file.as_raw_fd(), at, len, how) == 0 }
        })
    }

    /// Does what has these bytes read from the disk, where the host doesn't have them, and sees to it that no vCPU reads them until they are there.
    fn brings<T>(&self, bytes: &Range<u64>, read: impl FnOnce() -> T) -> T {
        if !self.has_to_watch() || self.host.needs_no_disk(bytes) {
            return read();
        }
        let (had, its) = self.host.brings(bytes, read);
        lock(&self.ahead).ranges.push(its);
        self.is_ahead.notify_one();
        had
    }

    /// Whether [`Stored::watch_ahead`] has something to do here.
    pub(crate) fn has_to_watch(&self) -> bool {
        self.host.asks == Asks::Counts
    }

    /// Looks what of that has come, until [`Stored::end`].
    pub(crate) fn watch_ahead(&self) {
        let mut all = Vec::new();
        loop {
            let mut ahead = lock(&self.ahead);
            while all.is_empty() && ahead.ranges.is_empty() && !ahead.is_over {
                ahead = (self.is_ahead.wait(ahead)).unwrap_or_else(PoisonError::into_inner);
            }
            if ahead.is_over {
                return;
            }
            all.append(&mut ahead.ranges);
            drop(ahead);
            all.retain(|bytes| {
                let has_come = self.host.has_come(bytes);
                if has_come {
                    self.host.ends(bytes);
                }
                !has_come
            });
            if !all.is_empty() {
                std::thread::sleep(COMES);
            }
        }
    }

    /// Does the reads that a vCPU calls for, on its own thread. False: as in `save`.
    pub(crate) fn read(&self, low: &Memory, place: u32, count: u32) -> bool {
        let Some(places) = low.items(low.shared().reads_at.load(SeqCst), ITEMS) else {
            return false;
        };
        let its = places
            .get(place as usize..)
            .and_then(|places| places.get(..count as usize));
        its.is_some_and(|its| {
            let are_read = its.iter().all(|item| {
                let is_read = item.what == Do::Read as u32;
                if is_read {
                    item.done.store(self.copy(low, item), SeqCst);
                }
                is_read
            });
            self.late.note(its);
            are_read
        })
    }

    /// Copies what the host has in memory, and leaves the rest to a thread that may wait, for the disk or for a lock.
    fn copy(&self, low: &Memory, item: &Item) -> u32 {
        let (at, len) = (item.to, item.len);
        if !self.has(item) || !low.has(item) || !(1..=LONGEST).contains(&len) {
            return FAILED;
        }
        let had = |had: bool| if had { DONE } else { FAILED };
        if let Some(mut disk) = lock_now(&self.disk)
            && let Some(n) = disk.find(at, len)
        {
            let bytes = match &disk.ranges[n].how {
                How::Asked | How::Read | How::Void => return LATE,
                How::Here(bytes) | How::Had(bytes) => Arc::clone(bytes),
                How::Failed => {
                    disk.ranges.remove(n);
                    return FAILED;
                }
            };
            if self.is_in_memory(item) {
                disk.ranges.remove(n);
            } else {
                disk.ranges[n].how = How::Had(Arc::clone(&bytes));
            }
            drop(disk);
            return had(low.put(item.at, &bytes).is_ok());
        }
        // If it fails a page has gone since, or can't be read. The thread that reads it from the disk finds out which.
        if self.is_in_memory(item) && low.fill(&self.file, item, self.host.flags()) {
            return DONE;
        }
        let Some(mut disk) = lock_now(&self.disk) else {
            return LATE;
        };
        // Another vCPU may have asked for it since.
        if disk.has_room() && disk.find(at, len).is_none() {
            let how = How::Asked;
            disk.ranges.push(Brought { at, len, how });
            self.more.notify_one();
        }
        LATE
    }

    /// Whether the host has all of it in memory, and not on its way there: a read of that would wait.
    fn is_in_memory(&self, item: &Item) -> bool {
        self.takes.is_none() && self.host.has(item.to..item.to + item.len)
    }

    /// Reads from the disk what vCPUs were told to come back for, until [`Stored::end`].
    pub(crate) fn read_slowly(&self) {
        let mut disk = lock(&self.disk);
        while !disk.is_over {
            let mut ranges = disk.ranges.iter_mut();
            let Some(its) = ranges.find(|its| matches!(its.how, How::Asked)) else {
                disk = (self.more.wait(disk)).unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            its.how = How::Read;
            let (at, len) = (its.at, its.len);
            drop(disk);
            let mut bytes = vec![0; len as usize];
            let since = Instant::now();
            if let Some(takes) = self.takes {
                std::thread::sleep(takes);
            }
            let its = at..at + len;
            if self.has_to_watch() {
                // What lies behind it is late only for as long as this takes, and not until the disk has answered.
                self.read_ahead(&its);
            }
            let read = || self.file.read_exact_at(&mut bytes, at).is_ok();
            let had = self.brings(&its, read);
            let took = since.elapsed().as_micros() as u64;
            self.longest.fetch_max(took, SeqCst);
            disk = lock(&self.disk);
            if let Some(n) = disk.find(at, len) {
                match (&disk.ranges[n].how, had) {
                    (How::Void, _) => _ = disk.ranges.remove(n),
                    (_, true) => disk.ranges[n].how = How::Here(Arc::new(bytes)),
                    (_, false) => disk.ranges[n].how = How::Failed,
                }
                disk.keeps_few();
            }
        }
    }

    /// How long the disk took for one read at the most.
    pub(crate) fn longest(&self) -> Duration {
        Duration::from_micros(self.longest.load(SeqCst))
    }

    /// No vCPU runs any more.
    pub(crate) fn end(&self) {
        lock(&self.disk).is_over = true;
        self.more.notify_all();
        lock(&self.ahead).is_over = true;
        self.is_ahead.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEN: u64 = 16 * PAGE;

    fn item(what: Do, at: u64, to: u64, len: u64) -> Item {
        Item {
            what: what as u32,
            at,
            to,
            len,
            ..Item::default()
        }
    }

    /// A file of ones, and memory to read it into.
    fn stored() -> (Stored, Memory) {
        let file = tempfile();
        file.write_all_at(&[1; LEN as usize], 0).unwrap();
        (
            Stored::new(file, LEN, None).unwrap(),
            Memory::new(LEN).unwrap(),
        )
    }

    fn tempfile() -> File {
        // SAFETY: the name ends with a zero, and it makes a new file without one on a disk.
        let fd = unsafe { libc::memfd_create(c"file".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: the kernel just gave us this descriptor.
        File::from(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// As if the host didn't have this range in its memory.
    fn ask(stored: &Stored, at: u64, len: u64) {
        let how = How::Asked;
        let mut disk = lock(&stored.disk);
        // Whoever found the lock taken had it from the host's memory, and left what the disk gave.
        if disk.find(at, len).is_none() {
            disk.ranges.push(Brought { at, len, how });
        }
        drop(disk);
        stored.more.notify_one();
    }

    #[test]
    fn what_the_host_has_is_copied_at_once_and_nothing_outside_of_the_file_or_the_memory() {
        let (stored, low) = stored();
        let read = |at, to, len| stored.copy(&low, &item(Do::Read, at, to, len));
        assert_eq!(read(5, 4000, 200), DONE);
        assert_eq!(
            low.copy(4, 202).unwrap(),
            [&[0][..], &[1; 200], &[0]].concat()
        );
        for (at, to, len) in [
            (0, LEN - 1, 2),
            (LEN - 1, 0, 2),
            (0, 0, 0),
            (0, u64::MAX, 2),
        ] {
            assert_eq!(read(at, to, len), FAILED);
        }
    }

    /// Has the kernel refuse this thread all that takes the lock of the process's address space, for which it could wait behind others.
    fn may_not_wait_for_the_map() {
        let when = |code: u32, k: i64, [jt, jf]: [u8; 2]| libc::sock_filter {
            code: code as u16,
            jt,
            jf,
            k: k as u32,
        };
        let refused = [
            libc::SYS_mincore,
            libc::SYS_madvise,
            libc::SYS_mmap,
            libc::SYS_mprotect,
        ];
        let end = |k| when(libc::BPF_RET | libc::BPF_K, k, [0, 0]);
        // The number of the call is the first of what the filter is given.
        let mut filter = vec![when(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, [0, 0])];
        for (n, call) in refused.into_iter().enumerate() {
            let to_the_last = (refused.len() - n) as u8;
            let is = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
            filter.push(when(is, call, [to_the_last, 0]));
        }
        filter.push(end(i64::from(libc::SECCOMP_RET_ALLOW)));
        filter.push(end(i64::from(
            libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32,
        )));
        let program = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_mut_ptr(),
        };
        // SAFETY: it is for this thread alone, and touches no memory.
        let done = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        assert_eq!(done, 0);
        let (what, how) = (libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER);
        // SAFETY: the kernel copies the program, which lives until then.
        let done = unsafe { libc::prctl(what, how, &raw const program) };
        assert_eq!(done, 0);
    }

    /// One that stands in line there waits for all that others do to the process's memory: 0.38 s after a resume on a slow disk.
    #[test]
    fn a_vcpu_reads_what_the_host_has_and_never_asks_for_the_lock_of_the_address_space() {
        let on_a_disk = std::env::temp_dir().join(format!("rootstock-asks-{}", std::process::id()));
        let options = &mut File::options();
        let options = options.read(true).write(true).create_new(true);
        let file = options.open(&on_a_disk).unwrap();
        std::fs::remove_file(on_a_disk).unwrap();
        for file in [file, tempfile()] {
            file.write_all_at(&[1; LEN as usize], 0).unwrap();
            let stored = Stored::new(file, LEN, None).unwrap();
            if stored.host.asks == Asks::Looks {
                // The kernel has no other way, or this container forbids it.
                continue;
            }
            let low = Memory::new(LEN).unwrap();
            let had = std::thread::scope(|scope| {
                let vcpu = scope.spawn(|| {
                    may_not_wait_for_the_map();
                    let its = [(0, 100, 300), (PAGE, PAGE, LEN - PAGE)];
                    its.map(|(at, to, len)| stored.copy(&low, &item(Do::Read, at, to, len)))
                });
                vcpu.join().unwrap()
            });
            assert_eq!(had, [DONE; 2], "{:?}", stored.host.asks);
            assert_eq!(low.copy(0, 300).unwrap(), [1; 300]);
        }
    }

    #[test]
    fn what_is_on_its_way_from_the_disk_is_late_until_it_has_come() {
        let (stored, low) = stored();
        if !stored.has_to_watch() {
            return;
        }
        let read = item(Do::Read, 0, 100, 300);
        // The kernel says that it has the page, and that is all that can be asked without waiting.
        let during = || stored.copy(&low, &read);
        let (during, its) = stored.host.brings(&(0..PAGE), during);
        assert_eq!(during, LATE);
        // Until a thread has looked.
        assert_eq!(stored.copy(&low, &item(Do::Read, 0, 100, 301)), LATE);
        assert_eq!(its, 0..LEN, "a piece is no longer than the file");
        assert!(stored.host.has_come(&its));
        stored.host.ends(&its);
        assert_eq!(stored.copy(&low, &item(Do::Read, 0, 100, 302)), DONE);
    }

    /// bcachefs reads whole extents, and a vCPU stood for 0.35 s at a page behind the end of what was asked for.
    #[test]
    fn what_a_file_system_may_bring_in_unasked_is_late_until_the_ask_is_over() {
        const LONG: u64 = 4 << 20;
        let file = tempfile();
        file.write_all_at(&vec![1; LONG as usize], 0).unwrap();
        let stored = Stored::new(file, LONG, None).unwrap();
        let low = Memory::new(LEN).unwrap();
        if !stored.has_to_watch() {
            return;
        }
        let read = |to| stored.copy(&low, &item(Do::Read, 0, to, 300));
        let ats = [0, 100 << 10, 1 << 20, 3 << 20];
        let (during, its) = stored.host.brings(&(0..PAGE), || ats.map(read));
        assert_eq!(during, [LATE, LATE, LATE, DONE]);
        // Nothing of it is on its way in truth. So only the piece that was asked for is still to be looked at.
        assert_eq!(its, 0..128 << 10);
        let ats = ats.map(|at| at + 1);
        assert_eq!(ats.map(read), [LATE, LATE, DONE, DONE]);
    }

    #[test]
    fn what_was_read_ahead_is_soon_on_its_way_no_more_and_a_hole_too() {
        let file = tempfile();
        file.set_len(LEN).unwrap();
        file.write_all_at(&[1; PAGE as usize], 0).unwrap();
        let stored = Stored::new(file, LEN, None).unwrap();
        let low = Memory::new(LEN).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| stored.watch_ahead());
            let ahead = item(Do::ReadAhead, 0, 0, LEN);
            assert_eq!(stored.act(&low, &ahead), Some(()));
            let since = Instant::now();
            // No thread reads what is late here, so it can only come from the host's memory.
            while stored.copy(&low, &item(Do::Read, 0, 0, PAGE)) != DONE
                && since.elapsed().as_secs() < 10
            {
                lock(&stored.disk).ranges.clear();
                std::thread::yield_now();
            }
            stored.end();
            assert!(since.elapsed().as_secs() < 10, "it is on its way for good");
        });
    }

    #[test]
    fn what_the_disk_gave_is_there_for_who_comes_back_unless_it_was_written_since() {
        let (stored, low) = stored();
        low.put(PAGE, &[2; PAGE as usize]).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| stored.read_slowly());
            for turn in 0..200 {
                let read = item(Do::Read, 0, 100, 300);
                ask(&stored, read.to, read.len);
                assert!([LATE, DONE].contains(&stored.copy(&low, &read)));
                for _ in 0..turn {
                    std::hint::spin_loop();
                }
                let write = item(Do::Write, PAGE, 0, PAGE);
                low.put(PAGE, &[turn as u8; PAGE as usize]).unwrap();
                stored.act(&low, &write).unwrap();
                lock(&stored.disk).written(write.to, write.len);
                let since = Instant::now();
                while stored.copy(&low, &read) != DONE {
                    assert!(since.elapsed().as_secs() < 10);
                }
                assert_eq!(low.copy(0, 300).unwrap(), [turn as u8; 300]);
            }
            stored.end();
        });
    }

    /// The monitor's memory for one part may lie in several places, which makes several items of it, and it asks for all of them until all are
    /// there at once.
    #[test]
    fn items_of_one_part_that_the_disk_gave_one_after_the_other_are_all_there_in_the_end() {
        let (_, low) = stored();
        let file = tempfile();
        // Nothing was ever written there, so no memory has it, however often it is read.
        file.set_len(LEN).unwrap();
        let stored = Stored::new(file, LEN, None).unwrap();
        let its = [0, PAGE].map(|at| item(Do::Read, at, at, PAGE));
        std::thread::scope(|scope| {
            scope.spawn(|| stored.read_slowly());
            let is_read = |at| {
                let disk = lock(&stored.disk);
                let n = disk.find(at, PAGE);
                n.is_none_or(|n| !disk.ranges[n].is_on_its_way())
            };
            let since = Instant::now();
            let waits = || {
                while ![0, PAGE].into_iter().all(is_read) && since.elapsed().as_secs() < 10 {
                    std::thread::yield_now();
                }
            };
            // The first one is through before anybody asks for the second.
            assert_eq!(stored.copy(&low, &its[0]), LATE);
            waits();
            let asked = (1..=100).find(|_| {
                let had = its.each_ref().map(|item| stored.copy(&low, item));
                waits();
                had == [DONE; 2]
            });
            stored.end();
            assert!(asked.is_some(), "one of them was late each time");
        });
    }

    #[test]
    fn the_log_says_how_many_calls_found_a_part_in_pieces_and_not_whole() {
        let late = Late::default();
        assert_eq!(late.told(), None);
        for (tos, dones) in [
            ([0, PAGE], [DONE, DONE]),
            ([0, 2 * PAGE], [DONE, LATE]),
            ([0, PAGE], [LATE, LATE]),
            ([0, PAGE], [DONE, LATE]),
        ] {
            let its = [0, 1].map(|n| item(Do::Read, 0, tos[n], PAGE));
            (its.iter().zip(dones)).for_each(|(item, done)| item.done.store(done, SeqCst));
            late.note(&its);
        }
        let told = late.told().unwrap();
        assert!(
            told.contains(" 3 found something late, 2 of them ") && told.contains(" 1 had some"),
            "{told}"
        );
    }

    #[test]
    fn what_was_had_and_then_what_came_first_makes_room_for_what_comes() {
        let mut disk = Disk::default();
        let most = KEPT / PAGE;
        for at in 0..most + 2 {
            let how = match at {
                0 => How::Asked,
                3 => How::Had(Arc::default()),
                _ => How::Here(Arc::default()),
            };
            disk.ranges.push(Brought { at, len: 1, how });
        }
        disk.keeps_few();
        let is_there = |disk: &Disk| [0, 1, 2, 3].map(|at| disk.find(at, 1).is_some());
        assert_eq!(is_there(&disk), [true, true, true, false]);
        let (at, how) = (most + 2, How::Here(Arc::default()));
        disk.ranges.push(Brought { at, len: 1, how });
        disk.keeps_few();
        assert_eq!(is_there(&disk), [true, false, true, false]);
        assert_eq!(disk.ranges.len() as u64, most + 1);
    }

    #[test]
    fn whoever_has_the_lock_and_no_cpu_holds_up_no_vcpu() {
        let (stored, low) = stored();
        let has = lock(&stored.disk);
        // What the host has in memory is there all the same. The rest is late: nobody can say what has come of it.
        assert_eq!(stored.copy(&low, &item(Do::Read, 0, 100, 300)), DONE);
        assert_eq!(low.copy(0, 300).unwrap(), [1; 300]);
        // Nothing was ever written behind the file's bytes, so no memory has it.
        let file = tempfile();
        file.set_len(LEN).unwrap();
        let empty = Stored::new(file, LEN, None).unwrap();
        let its = lock(&empty.disk);
        assert_eq!(empty.copy(&low, &item(Do::Read, 0, 100, 300)), LATE);
        drop((has, its));
        assert_eq!(lock(&empty.disk).ranges.len(), 0);
    }

    #[test]
    fn a_range_that_nobody_comes_back_for_makes_room_for_others() {
        let (stored, low) = stored();
        for n in 0..MOST as u64 {
            let how = if n == 70 { How::Failed } else { How::Asked };
            let (at, len) = (n, 1);
            lock(&stored.disk).ranges.push(Brought { at, len, how });
        }
        assert_eq!(stored.copy(&low, &item(Do::Read, 0, 70, 1)), FAILED);
        assert_eq!(stored.copy(&low, &item(Do::Read, 0, 70, 1)), DONE);
        assert_eq!(stored.copy(&low, &item(Do::Read, 0, 71, 1)), LATE);
    }
}
