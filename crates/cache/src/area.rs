//! Memory with two addresses: one the cache writes through, and one that is handed out.

use alloc::sync::Arc;
use core::mem::ManuallyDrop;
use core::ops::Range;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicUsize, Ordering};

use crate::Key;
use crate::extents::Extents;
use crate::lock::{Lock, Waits};
use crate::orders::step;

/// A range of memory for code or for tables, at most 2 GiB less one grain.
pub struct Area {
    write: NonNull<u8>,
    run: u64,
    len: u32,
}

// SAFETY: the memory is the area's alone (`Area::new`), and has no tie to a thread.
unsafe impl Send for Area {}

/// A lookup table's entry: an ARM address and its host code. Translated code reads it with one
/// 16-byte load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C, align(16))]
pub struct Entry {
    pub pc: u64,
    pub host: u64,
}

impl Entry {
    /// What the entry `offset` bytes into its table is while it holds no code: that of an address which
    /// belongs to another entry, so nobody finds it here. An address that no instruction can have would
    /// not do, as a branch may go to any.
    #[must_use]
    pub const fn empty(offset: u32) -> Entry {
        let pc = if offset == 0 { 4 } else { 0 };
        Entry { pc, host: 0 }
    }
}

impl Area {
    /// `len` bytes that are written at `write` and read or run at `run`, by this or another CPU.
    /// `None` if it is too long, or either address is not a multiple of 64.
    ///
    /// # Safety
    ///
    /// `write` is good for writes of `len` bytes for as long as the area lives, and nothing else
    /// writes them.
    #[must_use]
    pub unsafe fn new(write: NonNull<u8>, run: u64, len: usize) -> Option<Area> {
        let len = u32::try_from(len)
            .ok()
            .filter(|&len| len <= i32::MAX as u32 - 63)?;
        let aligned = write.as_ptr() as usize % 64 == 0 && run.is_multiple_of(64);
        (aligned && run.checked_add(u64::from(len)).is_some()).then_some(Area { write, run, len })
    }

    /// The address handed out for its first byte.
    #[must_use]
    pub fn start(&self) -> u64 {
        self.run
    }

    /// Its entries, for whoever only reads them.
    pub(crate) fn entries(&self) -> Entries {
        Entries {
            from: self.write,
            run: self.run,
            len: self.len,
        }
    }

    /// Its bytes, of which there are always some.
    #[must_use]
    #[expect(clippy::len_without_is_empty, reason = "it never is")]
    pub const fn len(&self) -> u32 {
        self.len
    }

    /// All of it, free. Whoever takes or gives a part waits for others by `waits`.
    ///
    /// # Safety
    ///
    /// The area lives as long as the last clone of this, and nothing of it has been given out by another.
    pub(crate) unsafe fn space(&self, waits: Waits) -> Space {
        Space {
            write: self.write,
            run: self.run,
            free: Arc::new(Free {
                extents: Lock::new(Extents::new(self.len), waits),
                ranges: AtomicUsize::new(1),
                held: AtomicUsize::new(0),
            }),
        }
    }

    /// The address handed out for the byte at `at`.
    pub(crate) fn run(&self, at: u32) -> u64 {
        self.run + u64::from(at)
    }

    /// Copies `bytes` to `at`, where nothing runs or reads.
    pub(crate) fn copy(&mut self, at: u32, bytes: &[u8]) {
        let to = self.at(at, bytes.len());
        // SAFETY: `at` checked the range, and `bytes` is no part of the area, whose memory no
        // reference points into.
        unsafe { to.copy_from_nonoverlapping(NonNull::from(bytes).cast(), bytes.len()) };
    }

    /// Asks for the memory at `at`, for whoever goes there soon.
    pub(crate) fn fetch(&self, at: u32) {
        fetch(self.write.as_ptr().wrapping_add(at as usize));
    }

    /// Adds `more` to the 8 bytes at `at`, where nothing runs or reads.
    pub(crate) fn add(&mut self, at: u32, more: u64) {
        let to = self.at(at, 8).cast::<u64>();
        // SAFETY: `at` checked the range, and only this area's holder writes it.
        let value = unsafe { to.read_unaligned() };
        // SAFETY: the same.
        unsafe { to.write_unaligned(value.wrapping_add(more)) };
    }

    /// Writes 4 bytes in one store, while other CPUs may be running or reading them.
    pub(crate) fn store(&mut self, at: u32, value: u32) {
        assert!(at.is_multiple_of(4), "a displacement is not aligned");
        let to = self.at(at, 4).cast::<AtomicU32>();
        step();
        // SAFETY: `at` checked the range, it is aligned, and an atomic may be shared.
        unsafe { to.as_ref() }.store(value, Ordering::Release);
    }

    /// Some bytes, which nobody writes now.
    #[cfg(feature = "checks")]
    pub(crate) fn bytes(&self, at: u32, len: usize) -> alloc::vec::Vec<u8> {
        let mut bytes = alloc::vec![0; len];
        let from = self.at(at, len);
        // SAFETY: `at` checked the range, and `bytes` is as long.
        unsafe {
            from.as_ptr()
                .copy_to_nonoverlapping(bytes.as_mut_ptr(), len)
        };
        bytes
    }

    /// Reads 4 bytes that nobody writes any more.
    pub(crate) fn load(&self, at: u32) -> u32 {
        let from = self.at(at, 4).cast::<u32>();
        // SAFETY: `at` checked the range, and no other CPU writes there.
        unsafe { from.read_unaligned() }
    }

    /// Writes an entry in one 16-byte store, while other CPUs may be reading it.
    pub(crate) fn store_entry(&mut self, at: u32, entry: Entry) {
        assert!(at.is_multiple_of(16), "an entry is not aligned");
        let to = self.at(at, 16).cast::<Entry>();
        step();
        // SAFETY: `at` checked the range and it is aligned; only this area's holder writes it.
        unsafe { store_16(to, entry) };
    }

    /// Fills these bytes of the lookup table at `at` with empty entries. No CPU uses it yet.
    pub(crate) fn empty_entries(&mut self, at: u32, part: Range<u32>) {
        const ENTRY: u32 = size_of::<Entry>() as u32;
        let is_whole = |at: u32| at.is_multiple_of(ENTRY);
        assert!(is_whole(at) && is_whole(part.start) && is_whole(part.end));
        let to = self.at(at, part.end as usize).cast::<Entry>();
        for index in part.start / ENTRY..part.end / ENTRY {
            // SAFETY: `at` checked the range, which this stays in.
            let to = unsafe { to.add(index as usize) };
            // SAFETY: it is aligned, and only this area's holder writes it. Nobody reads it before the
            // caller hands the table out.
            unsafe { to.write(Entry::empty(index * ENTRY)) };
        }
    }

    /// What is at `at`.
    pub(crate) fn entry(&self, at: u32) -> Entry {
        assert!(at.is_multiple_of(16), "an entry is not aligned");
        let from = self.at(at, 16).cast::<Entry>();
        // SAFETY: `at` checked the range and it is aligned. Only this area's holder writes it, so the
        // read races with no write.
        unsafe { from.read() }
    }

    /// Writes `empty` to `at` if what is there leads to `host`.
    pub(crate) fn clear_entry(&mut self, at: u32, host: u64, empty: Entry) {
        if self.entry(at).host == host {
            self.store_entry(at, empty);
        }
    }

    fn at(&self, at: u32, len: usize) -> NonNull<u8> {
        assert!(
            at as usize + len <= self.len as usize,
            "a write outside the area"
        );
        // SAFETY: inside the area, which `new` was given whole.
        unsafe { self.write.add(at as usize) }
    }
}

/// Asks for a line of memory. Whoever is about to go to many that are at no other's side asks for all of them first: one that comes from
/// memory takes some 100 ns, and ten or more can be on their way at once.
pub(crate) fn fetch<T>(at: *const T) {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: it only says what will be read, and at an address without memory it does nothing.
    unsafe {
        core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(at.cast());
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = at;
}

/// What is free of an [`Area`].
#[derive(Clone)]
pub(crate) struct Space {
    write: NonNull<u8>,
    run: u64,
    free: Arc<Free>,
}

struct Free {
    extents: Lock<Extents>,
    /// How many ranges it has, for whoever only wants to know that.
    ranges: AtomicUsize,
    /// How many are held for somebody.
    held: AtomicUsize,
}

// SAFETY: it has no tie to a thread, and only gives out what nobody else has.
unsafe impl Send for Space {}
// SAFETY: the same, by the lock.
unsafe impl Sync for Space {}

impl Space {
    /// Some bytes, for a page if somebody made room for it.
    pub(crate) fn take(&self, len: u32, whose: Option<&Key>) -> Option<Room<'_>> {
        let at = self.change(|free| free.take(len, whose))?;
        Some(Room {
            space: self,
            at,
            front: 0,
            len,
        })
    }

    /// The same for a block that a unit has beside its own memory: with others, away from units.
    pub(crate) fn take_small(&self, len: u32) -> Option<Room<'_>> {
        let at = self.change(|free| free.take_small(len))?;
        Some(Room {
            space: self,
            at,
            front: 0,
            len,
        })
    }

    /// Gives back what was [kept](Room::keep), once no CPU can be there any more.
    pub(crate) fn give(&self, at: u32, len: u32) {
        #[cfg(all(test, not(feature = "orders")))]
        self.spoil(at, len);
        self.change(|free| free.give(at, len));
    }

    /// Fills room that is about to be free with `int3`, so that a test sees who still goes by what was there.
    #[cfg(all(test, not(feature = "orders")))]
    fn spoil(&self, at: u32, len: u32) {
        // SAFETY: inside the area, as `take` gave it out.
        let from = unsafe { self.write.add(at as usize) };
        // SAFETY: the same, and by the caller's word no CPU is there any more.
        unsafe { from.write_bytes(crate::x86::INT3, len as usize) };
    }

    /// The free ranges, each with its length, in order.
    #[cfg(all(test, not(feature = "orders")))]
    pub(crate) fn ranges(&self) -> alloc::vec::Vec<(u32, u32)> {
        self.free.extents.lock().all().collect()
    }

    fn change<T>(&self, how: impl FnOnce(&mut Extents) -> T) -> T {
        let mut extents = self.free.extents.lock();
        let result = how(&mut extents);
        let ranges = extents.ranges();
        self.free.ranges.store(ranges, Ordering::Relaxed);
        self.free.held.store(extents.held(), Ordering::Relaxed);
        result
    }

    /// Holds a range for units of a page: see [`Extents::hold`].
    pub(crate) fn hold(&self, whose: Key, range: Range<u32>) {
        self.change(|free| free.hold(whose, range));
    }

    /// Holds nothing any more for units of a page and a length, or for anyone.
    pub(crate) fn let_go(&self, whose: Option<(&Key, u32)>) {
        // Whoever has something held knows of it.
        if self.free.held.load(Ordering::Relaxed) > 0 {
            self.change(|free| free.let_go(whose));
        }
    }

    /// Whether a range is held for units of a page and a length.
    pub(crate) fn is_held(&self, len: u32, whose: &Key) -> bool {
        self.free.extents.lock().is_held(len, whose)
    }

    /// Where something ends that is held for somebody and lies in a range at least in part.
    pub(crate) fn held_in(&self, range: &Range<u32>) -> Option<u32> {
        self.free.extents.lock().held_in(range)
    }

    /// The bytes that it takes to know what is free. A moment ago, if somebody takes or gives just now.
    pub(crate) fn notes(&self) -> usize {
        /// A range is in two trees, whose nodes have room for 11 in 112 bytes and may be half empty, and in the nodes above them.
        const RANGE: usize = 64;
        self.free.ranges.load(Ordering::Relaxed) * RANGE
    }

    /// The bytes that are free.
    pub(crate) fn free(&self) -> u64 {
        self.free.extents.lock().free()
    }

    /// Where the shelves of blocks end that a place is on, if it is on one.
    pub(crate) fn shelves_at(&self, at: u32) -> Option<u32> {
        self.free.extents.lock().shelves_at(at)
    }

    /// How far it is free from a place on, if it is.
    pub(crate) fn free_at(&self, at: u32) -> Option<u32> {
        self.free.extents.lock().free_at(at)
    }

    /// Holds so many free bytes in one piece for a page, if there are.
    pub(crate) fn hold_free(&self, len: u32, whose: Key) -> bool {
        self.change(|free| free.hold_free(len, whose))
    }
}

/// A part of an [`Area`] that nobody else knows of, to be written without the cache's lock. It is free again if it isn't kept.
pub(crate) struct Room<'a> {
    space: &'a Space,
    at: u32,
    /// What is counted from here on, and not from the start.
    front: u32,
    len: u32,
}

impl<'a> Room<'a> {
    /// The same, with all places so much further on.
    pub(crate) fn behind(self, front: u32) -> Room<'a> {
        assert!(front <= self.len, "a room has less");
        let mut room = self;
        room.front = front;
        room
    }

    /// Copies `bytes` to `at`.
    pub(crate) fn copy(&mut self, at: u32, bytes: &[u8]) {
        assert!(
            (self.front + at) as usize + bytes.len() <= self.len as usize,
            "a write outside the room"
        );
        // SAFETY: inside the area, as the room is, by the check above.
        let to = unsafe { self.space.write.add((self.at + self.front + at) as usize) };
        // SAFETY: the same. `Extents` gave this range to nobody else, and no reference points into the area.
        unsafe { to.copy_from_nonoverlapping(NonNull::from(bytes).cast(), bytes.len()) };
    }

    /// The address handed out for the byte at `at`.
    pub(crate) fn run(&self, at: u32) -> u64 {
        self.space.run + u64::from(self.at + self.front + at)
    }

    /// Somebody will know of it. Returns where 0 is in the area.
    pub(crate) fn keep(self) -> u32 {
        let room = ManuallyDrop::new(self);
        room.at + room.front
    }
}

impl Drop for Room<'_> {
    fn drop(&mut self) {
        self.space.give(self.at, self.len);
    }
}

/// The memory of an [`Area`], to read entries and bytes of while the area's holder and other CPUs write
/// them.
pub(crate) struct Entries {
    from: NonNull<u8>,
    run: u64,
    len: u32,
}

// SAFETY: it has no tie to a thread, and reads with one atomic access what is written with one.
unsafe impl Send for Entries {}
// SAFETY: the same.
unsafe impl Sync for Entries {}

impl Entries {
    pub(crate) fn len(&self) -> u32 {
        self.len
    }

    /// The address that others have for an offset, as [`Area::run`] says it.
    pub(crate) fn run(&self, at: u32) -> u64 {
        self.run + u64::from(at)
    }

    /// A byte of code, which other CPUs may be running or writing.
    pub(crate) fn byte(&self, at: u32) -> u8 {
        self.shared(at).load(Ordering::Relaxed)
    }

    /// Writes one, while other CPUs may be running it.
    #[cfg(feature = "checks")]
    pub(crate) fn store_byte(&self, at: u32, byte: u8) {
        step();
        self.shared(at).store(byte, Ordering::Release);
    }

    /// Writes one that nobody reads or runs yet: whoever does learns of it by a store behind this.
    pub(crate) fn set_unread(&self, at: u32, byte: u8) {
        self.shared(at).store(byte, Ordering::Relaxed);
    }

    fn shared(&self, at: u32) -> &AtomicU8 {
        assert!(at < self.len, "a byte outside of its area");
        // SAFETY: inside the area, by the check above.
        let to = unsafe { self.from.add(at as usize) };
        // SAFETY: the area lives as long as the cache that has this, and an atomic may be shared.
        unsafe { to.cast::<AtomicU8>().as_ref() }
    }

    /// Reads 4 bytes that nobody writes any more, as [`Area::load`] does.
    ///
    /// # Safety
    ///
    /// The area lives, and that is so of these bytes.
    pub(crate) unsafe fn word(&self, at: u32) -> u32 {
        assert!(at <= self.len - 4, "a word outside of its area");
        // SAFETY: inside the area, by the check above.
        let from = unsafe { self.from.add(at as usize) };
        // SAFETY: by the caller's word.
        unsafe { from.cast::<u32>().read_unaligned() }
    }

    /// The entry whose address for others is `run`, if the area has it.
    ///
    /// # Safety
    ///
    /// The area lives.
    pub(crate) unsafe fn load(&self, run: u64) -> Option<Entry> {
        step();
        let at = u32::try_from(run.checked_sub(self.run)?).ok()?;
        if !at.is_multiple_of(16) || self.len.checked_sub(16)? < at {
            return None;
        }
        // SAFETY: inside the area, by the check above.
        let from = unsafe { self.from.add(at as usize) };
        // SAFETY: it is aligned, as the area and `at` are, and the area lives by the caller's word.
        Some(unsafe { load_16(from.cast()) })
    }
}

/// Reads an entry at once, as translated code does: other CPUs may write it meanwhile.
///
/// CPUs with AVX, which is the least that we ask for, load and store 16 aligned bytes of cacheable memory at once.
/// Intel says so in its manual's volume 3A, "Guaranteed Atomic Operations" in the chapter "Multiple-Processor
/// Management", of `movdqa` among others, and AMD in its manual's volume 2, 7.3.2 "Access Atomicity", of any such
/// load or store. A `lock cmpxchg16b` would do too, but it takes the line from the other CPUs, also to read.
///
/// The monitor is built without vector registers, so the compiler can't be asked for one: this one keeps all 256 bits that it
/// had, and the instructions have the form of those in units (docs/interfaces/state.md, section 3).
///
/// # Safety
///
/// `from` is aligned and good for reads.
#[cfg(target_arch = "x86_64")]
pub(crate) unsafe fn load_16(from: NonNull<Entry>) -> Entry {
    let mut kept = [0_u128; 2];
    let (pc, host);
    // SAFETY: the caller's word, and a place here. The register is as it was. x86 orders the entry before the
    // code's bytes.
    unsafe {
        core::arch::asm!(
            "vmovups [{kept}], ymm0",
            "vmovdqa xmm0, [{from}]",
            "vmovq {pc}, xmm0",
            "vpextrq {host}, xmm0, 1",
            "vmovups ymm0, [{kept}]",
            kept = in(reg) &raw mut kept, from = in(reg) from.as_ptr(),
            pc = out(reg) pc, host = out(reg) host,
            options(nostack, preserves_flags),
        );
    }
    Entry { pc, host }
}

/// Writes an entry at once, as [`load_16`] reads it.
///
/// # Safety
///
/// `to` is aligned and good for writes.
#[cfg(target_arch = "x86_64")]
pub(crate) unsafe fn store_16(to: NonNull<Entry>, entry: Entry) {
    let mut kept = [0_u128; 2];
    // SAFETY: the caller's word, and a place here. The register is as it was. x86 orders the code's bytes before
    // the entry.
    unsafe {
        core::arch::asm!(
            "vmovups [{kept}], ymm0",
            "vmovq xmm0, {pc}",
            "vpinsrq xmm0, xmm0, {host}, 1",
            "vmovdqa [{to}], xmm0",
            "vmovups ymm0, [{kept}]",
            kept = in(reg) &raw mut kept, to = in(reg) to.as_ptr(),
            pc = in(reg) entry.pc, host = in(reg) entry.host,
            options(nostack, preserves_flags),
        );
    }
}

/// For the tests on an ARM host, of any kind: `ldp` is one access only with LSE2, and a pair read by `ldaxp` is
/// one if it can be written back.
///
/// # Safety
///
/// `from` is aligned and good for reads and writes.
#[cfg(target_arch = "aarch64")]
pub(crate) unsafe fn load_16(from: NonNull<Entry>) -> Entry {
    let (pc, host);
    // SAFETY: the caller's word. `ldaxp` orders the entry before the code's bytes.
    unsafe {
        core::arch::asm!(
            "2: ldaxp {pc}, {host}, [{from}]", "stxp {failed:w}, {pc}, {host}, [{from}]", "cbnz {failed:w}, 2b",
            pc = out(reg) pc, host = out(reg) host, failed = out(reg) _, from = in(reg) from.as_ptr(),
            options(nostack, preserves_flags),
        );
    }
    Entry { pc, host }
}

/// The same.
///
/// # Safety
///
/// `to` is aligned and good for reads and writes.
#[cfg(target_arch = "aarch64")]
pub(crate) unsafe fn store_16(to: NonNull<Entry>, entry: Entry) {
    // SAFETY: the caller's word. The barrier orders the code's bytes before the entry.
    unsafe {
        core::arch::asm!(
            "dmb ish", "2: ldxp {old}, xzr, [{to}]", "stxp {failed:w}, {pc}, {host}, [{to}]", "cbnz {failed:w}, 2b",
            "dmb ish", old = out(reg) _, failed = out(reg) _,
            pc = in(reg) entry.pc, host = in(reg) entry.host, to = in(reg) to.as_ptr(),
            options(nostack, preserves_flags),
        );
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::sync::atomic::AtomicBool;

    use super::*;

    #[test]
    fn an_entry_is_never_seen_half_written() {
        let mut area = crate::tests::area(64);
        let (from, entries) = (area.run(16), area.entries());
        area.store_entry(16, Entry { pc: 0, host: 0 });
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        // SAFETY: an entry of the area, which outlives the scope.
                        let entry = unsafe { load_16(NonNull::new(from as *mut Entry).unwrap()) };
                        assert_eq!(entry.pc, entry.host);
                        // SAFETY: the same.
                        let entry = unsafe { entries.load(from) }.unwrap();
                        assert_eq!(entry.pc, entry.host);
                    }
                });
            }
            for value in 0..1_000_000 {
                area.store_entry(
                    16,
                    Entry {
                        pc: value,
                        host: value,
                    },
                );
            }
            done.store(true, Ordering::Relaxed);
        });
    }
}
