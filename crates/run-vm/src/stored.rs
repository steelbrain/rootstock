//! The translation file as the monitor asks for it (docs/interfaces.md, section 8). What the host has in memory a vCPU's own thread copies, and
//! what it hasn't other threads read, so that no vCPU ever waits for a disk.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use abi::{Call, Do, ITEMS, Item};

use crate::Error;
use crate::kvm::Fd;
use crate::machine::Memory;

const PAGE: u64 = 4096;
/// Linux reads no more than some MiB for one call, whatever it names, and no less than this on any disk.
const AHEAD: u64 = 128 << 10;
/// A read has so many bytes at most.
const LONGEST: u64 = 1 << 20;
/// So many ranges are read from the disk or kept at once.
const MOST: usize = 128;
/// So often a thread that sleeps looks whether the machine has ended.
const LOOK: i32 = 5;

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

/// The file as memory that nobody ever touches: only so Linux tells which of its pages it has.
struct Map {
    at: NonNull<u8>,
    len: usize,
}

// SAFETY: it is a number, and nobody reads or writes there.
unsafe impl Send for Map {}
// SAFETY: as above.
unsafe impl Sync for Map {}

impl Map {
    fn of(file: &File, len: u64) -> Result<Map, Error> {
        let len = len as usize;
        let (null, fd) = (std::ptr::null_mut(), file.as_raw_fd());
        // SAFETY: a new mapping at an address of the kernel's choice.
        let at = unsafe { libc::mmap(null, len, libc::PROT_NONE, libc::MAP_SHARED, fd, 0) };
        let at = (at != libc::MAP_FAILED).then(|| NonNull::new(at.cast()));
        let at = at.flatten().ok_or_else(|| {
            let error = io::Error::last_os_error();
            Error::new(format!("mapping the translation file: {error}"))
        })?;
        Ok(Map { at, len })
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: the mapping is ours, and nobody uses it any more.
        unsafe { libc::munmap(self.at.as_ptr().cast(), self.len) };
    }
}

pub(crate) struct Stored {
    file: File,
    map: Map,
    pub(crate) len: u64,
    saves: Bell,
    /// What the host didn't have in memory, the first to be asked for first.
    disk: Mutex<Disk>,
    more: Condvar,
    /// The microseconds of the longest read from the disk.
    longest: AtomicU64,
    /// The host has nothing in memory, and a read from the disk takes so much longer.
    takes: Option<Duration>,
}

#[derive(Default)]
struct Disk {
    ranges: Vec<Brought>,
    /// Nobody asks for any more.
    is_over: bool,
}

/// A range of the file that comes from the disk, or has come and is kept until it is asked for again. So whoever asks gets on even where the
/// host has no memory to keep the file's pages, or doesn't tell what it has.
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
    Here(Vec<u8>),
    Failed,
}

impl Disk {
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
                How::Here(_) => return false,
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
        Ok(Stored {
            map: Map::of(&file, len)?,
            file,
            len,
            saves: Bell::new()?,
            disk: Mutex::default(),
            more: Condvar::new(),
            longest: AtomicU64::new(0),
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
                let how = libc::POSIX_FADV_WILLNEED;
                let mut starts = (at..at + len).step_by(AHEAD as usize);
                let done = starts.all(|from| {
                    let some = (at + len - from).min(AHEAD as i64);
                    // SAFETY: it touches no memory.
                    let done =
                        unsafe { libc::posix_fadvise(self.file.as_raw_fd(), from, some, how) };
                    done == 0
                });
                done.then_some(())
            }
            _ => None,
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
            its.iter().all(|item| {
                let is_read = item.what == Do::Read as u32;
                if is_read {
                    item.done.store(self.copy(low, item), SeqCst);
                }
                is_read
            })
        })
    }

    /// Copies what the host has in memory, and leaves the rest to a thread that may wait, for the disk or for a lock.
    fn copy(&self, low: &Memory, item: &Item) -> u32 {
        let (at, len) = (item.to, item.len);
        if !self.has(item) || !(1..=LONGEST).contains(&len) {
            return FAILED;
        }
        let had = |had: bool| if had { DONE } else { FAILED };
        if let Some(mut disk) = lock_now(&self.disk)
            && let Some(n) = disk.find(at, len)
        {
            if let How::Asked | How::Read | How::Void = disk.ranges[n].how {
                return LATE;
            }
            let its = disk.ranges.remove(n);
            drop(disk);
            let How::Here(bytes) = its.how else {
                return FAILED;
            };
            return had(low.put(item.at, &bytes).is_ok());
        }
        if self.is_in_memory(item) {
            // Unless the host needs its page just now, which costs one read of the disk.
            return had(low.fill(&self.file, item));
        }
        let Some(mut disk) = lock_now(&self.disk) else {
            return LATE;
        };
        if disk.ranges.len() == MOST {
            let is_done = |its: &Brought| matches!(its.how, How::Here(_) | How::Failed);
            let Some(n) = disk.ranges.iter().position(is_done) else {
                return LATE;
            };
            disk.ranges.remove(n);
        }
        // Another vCPU may have asked for it since.
        if disk.find(at, len).is_none() {
            let how = How::Asked;
            disk.ranges.push(Brought { at, len, how });
            self.more.notify_one();
        }
        LATE
    }

    /// Whether the host has all of it in memory, and not on its way there: a read of that would wait. Some file systems, bcachefs and NFS among
    /// them, don't know `RWF_NOWAIT`, and `cachestat` counts what is on its way.
    fn is_in_memory(&self, item: &Item) -> bool {
        if self.takes.is_some() {
            return false;
        }
        let from = item.to / PAGE * PAGE;
        let len = (item.to + item.len - from) as usize;
        let mut has = [0_u8; (LONGEST / PAGE) as usize + 2];
        // SAFETY: the item is inside the file, and so inside the mapping.
        let at = unsafe { self.map.at.add(from as usize) };
        // SAFETY: it touches nothing of the mapping, and writes a byte for each of its pages, for which there is room.
        let had = unsafe { libc::mincore(at.as_ptr().cast(), len, has.as_mut_ptr()) };
        let pages = &has[..len.div_ceil(PAGE as usize)];
        had == 0 && pages.iter().all(|page| page & 1 != 0)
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
            let had = self.file.read_exact_at(&mut bytes, at).is_ok();
            let took = since.elapsed().as_micros() as u64;
            self.longest.fetch_max(took, SeqCst);
            disk = lock(&self.disk);
            if let Some(n) = disk.find(at, len) {
                match (&disk.ranges[n].how, had) {
                    (How::Void, _) => _ = disk.ranges.remove(n),
                    (_, true) => disk.ranges[n].how = How::Here(bytes),
                    (_, false) => disk.ranges[n].how = How::Failed,
                }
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
