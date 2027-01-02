//! What of the translation file the host has in its memory, asked so that a vCPU's thread waits for nobody (docs/interfaces/vmm.md, section 8).
//!
//! `mincore` won't do: it takes the lock of the process's address space, and stands in line behind whoever wants to map or unmap memory, who may
//! wait for a disk or a graphics driver. `cachestat` takes no such lock, but counts pages that are still on their way from the disk, and a read
//! waits for those. `RWF_NOWAIT` doesn't. Where the file system refuses that, as bcachefs does, we count ourselves what is on its way: nobody else
//! reads the file from the disk.
//!
//! [`InMemory::has`] is on the hot path of every read that a vCPU calls for.

use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

use crate::Error;

const PAGE: u64 = 4096;
/// What is on its way is counted by pieces of so many bytes.
const PIECE: u64 = 128 << 10;
/// A file system may bring in more than it is asked for, as bcachefs does, which reads whole extents, but no more than so many bytes behind that.
const BEYOND: u64 = 2 << 20;
/// Its number is the same on all of Linux's CPUs, and `libc` hasn't it for each.
const CACHESTAT: libc::c_long = 451;
/// Nobody asks for more pages at once: a read has 1 MiB at most, which may begin and end within a page.
const MOST: usize = 258;

/// How a vCPU's thread asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Asks {
    /// `cachestat`, and the read then has to be one with `RWF_NOWAIT`.
    Tries,
    /// `cachestat` and our own count.
    Counts,
    /// `mincore`: the kernel is older than 6.5, or something forbids `cachestat`, as the filter of some containers does.
    Looks,
}

pub(crate) struct InMemory {
    pub(crate) asks: Asks,
    file: File,
    /// The file as memory that nobody ever touches, for `mincore`.
    map: Map,
    /// For each piece of the file so many reads from the disk are on their way there, for [`Asks::Counts`].
    on_the_way: Box<[AtomicU32]>,
}

impl InMemory {
    pub(crate) fn of(file: &File, len: u64) -> Result<InMemory, Error> {
        let file = file.try_clone().map_err(|error| {
            Error::new(format!(
                "a second descriptor of the translation file: {error}"
            ))
        })?;
        let tells = cached(&file, 0..PAGE).is_some();
        let asks = match (tells, knows_nowait(&file)) {
            (true, true) => Asks::Tries,
            (true, false) => Asks::Counts,
            (false, _) => Asks::Looks,
        };
        let pieces = if asks == Asks::Counts {
            len.div_ceil(PIECE)
        } else {
            0
        };
        Ok(InMemory {
            asks,
            map: Map::of(&file, len)?,
            file,
            on_the_way: (0..pieces).map(|_| AtomicU32::new(0)).collect(),
        })
    }

    /// Whether the host has all of these bytes, and a read of them, with [`InMemory::flags`], doesn't wait.
    pub(crate) fn has(&self, bytes: Range<u64>) -> bool {
        match self.asks {
            Asks::Looks => {
                let mut there = [0; MOST];
                let there = self.map.there(pages(bytes), &mut there);
                there.is_some_and(|there| there.iter().all(|page| page & 1 != 0))
            }
            // First the pages and then the count: who brings pages in counts before the first of them is there.
            _ => self.needs_no_disk(&bytes) && !self.is_on_its_way(&bytes),
        }
    }

    /// Whether the host has all of these bytes, or has asked the disk for them already.
    pub(crate) fn needs_no_disk(&self, bytes: &Range<u64>) -> bool {
        let pages = pages(bytes.clone());
        let count = (pages.end - pages.start) / PAGE;
        cached(&self.file, pages) == Some(count)
    }

    /// For `preadv2`.
    pub(crate) fn flags(&self) -> libc::c_int {
        match self.asks {
            Asks::Tries => libc::RWF_NOWAIT,
            Asks::Counts | Asks::Looks => 0,
        }
    }

    fn pieces(&self, bytes: &Range<u64>) -> &[AtomicU32] {
        if self.on_the_way.is_empty() {
            return &[];
        }
        let from = (bytes.start / PIECE) as usize;
        let to = bytes.end.div_ceil(PIECE) as usize;
        self.on_the_way.get(from..to).unwrap_or(&[])
    }

    fn is_on_its_way(&self, bytes: &Range<u64>) -> bool {
        self.pieces(bytes)
            .iter()
            .any(|count| count.load(SeqCst) != 0)
    }

    /// Has `read` bring these bytes in from the disk, and says what is on its way then. That counts as such until somebody calls
    /// [`InMemory::ends`] for it. It may wait, so it is not for a vCPU's thread.
    pub(crate) fn brings<T>(
        &self,
        bytes: &Range<u64>,
        read: impl FnOnce() -> T,
    ) -> (T, Range<u64>) {
        let len = self.map.len as u64;
        let most = bytes.start..(bytes.end + BEYOND).min(len);
        self.begins(&most);
        let had = read();
        let more = (bytes.end.next_multiple_of(PAGE)..most.end).step_by(PAGE as usize);
        let more = more.take_while(|at| !self.has_come(&(*at..at + PAGE)));
        let end = bytes.end + more.count() as u64 * PAGE;
        let its = bytes.start..end.next_multiple_of(PIECE).min(most.end);
        if its.end < most.end {
            self.ends(&(its.end..most.end));
        }
        (had, its)
    }

    fn begins(&self, bytes: &Range<u64>) {
        for count in self.pieces(bytes) {
            count.fetch_add(1, SeqCst);
        }
    }

    /// Nothing of it is on its way any more, as far as that one goes.
    pub(crate) fn ends(&self, bytes: &Range<u64>) {
        for count in self.pieces(bytes) {
            count.fetch_sub(1, SeqCst);
        }
    }

    /// Whether what the kernel was asked to read there has come: no page waits for the disk. It may wait itself, so it is not for a vCPU's thread.
    pub(crate) fn has_come(&self, bytes: &Range<u64>) -> bool {
        let pages = pages(bytes.clone());
        let mut some = pages.clone().step_by(PIECE as usize);
        some.all(|from| {
            let some = from..pages.end.min(from + PIECE);
            let mut there = [0; MOST];
            let Some(there) = self.map.there(some.clone(), &mut there) else {
                return true;
            };
            let some = some.step_by(PAGE as usize).zip(there);
            let mut missing = some.filter(|(_, there)| **there & 1 == 0);
            // One that neither says was never asked for, or has gone again.
            missing.all(|(at, _)| cached(&self.file, at..at + PAGE) == Some(0))
        })
    }
}

/// The whole pages that these bytes lie in.
fn pages(bytes: Range<u64>) -> Range<u64> {
    bytes.start / PAGE * PAGE..bytes.end.next_multiple_of(PAGE)
}

/// So many of these pages are in the host's memory or on their way there. `None`: the kernel doesn't tell.
fn cached(file: &File, pages: Range<u64>) -> Option<u64> {
    let range = [pages.start, pages.end - pages.start];
    // In memory, to be written, being written, gone, and gone lately.
    let mut is = [0_u64; 5];
    // SAFETY: it reads two numbers and writes five.
    let done = unsafe {
        libc::syscall(
            CACHESTAT,
            file.as_raw_fd(),
            range.as_ptr(),
            is.as_mut_ptr(),
            0,
        )
    };
    (done == 0).then_some(is[0])
}

/// Whether the file system can say that a read would wait, instead of waiting.
fn knows_nowait(file: &File) -> bool {
    let mut byte = [0_u8; 1];
    let to = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: byte.len(),
    };
    // SAFETY: it writes one byte at most, for which there is room.
    let had = unsafe { libc::preadv2(file.as_raw_fd(), &raw const to, 1, 0, libc::RWF_NOWAIT) };
    had >= 0 || io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
}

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

    /// For each of these pages whether it is there, in bit 0. `None`: they aren't all in the file, or too many, or the kernel doesn't tell.
    fn there<'a>(&self, pages: Range<u64>, room: &'a mut [u8; MOST]) -> Option<&'a [u8]> {
        if pages.end > (self.len as u64).next_multiple_of(PAGE) {
            return None;
        }
        let len = (pages.end - pages.start) as usize;
        let there = room.get_mut(..len / PAGE as usize)?;
        // SAFETY: inside the mapping, as checked above.
        let at = unsafe { self.at.add(pages.start as usize) };
        // SAFETY: it touches nothing of the mapping, and writes a byte for each of its pages, for which there is room.
        let had = unsafe { libc::mincore(at.as_ptr().cast(), len, there.as_mut_ptr()) };
        (had == 0).then_some(&*there)
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: the mapping is ours, and nobody uses it any more.
        unsafe { libc::munmap(self.at.as_ptr().cast(), self.len) };
    }
}
