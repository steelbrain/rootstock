//! What is known of one page of code. Whoever comes to it reads it without a lock.

use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering, fence};

use unit::Ctx;

use super::starts::{Entries, Head, Starts};
use crate::moments::Moment;
use crate::orders::step;
use crate::store::PageDigest;
use crate::{Key, NONE};

/// The record. Its number may be another page's one day, and `life` says so.
#[repr(align(64))]
pub(crate) struct Code {
    /// Even: the page stands. Odd: it goes, or moves, or nobody has the number. It goes up at both ends of that.
    life: AtomicU32,
    ctx: AtomicU32,
    /// Written only while `life` is odd.
    frame: AtomicU64,
    va_page: AtomicU64,
    /// The number of its run, whose mark a vCPU needs to come here, or [`Code::ASLEEP`] or [`Code::OPEN`]. Who reads it may go
    /// by it until his next `quiet`.
    run: AtomicU32,
    /// Where its units can be entered: from [`Starts::share`], or null.
    starts: AtomicPtr<Head>,
    /// Somebody has asked for the page since those that nobody uses were last looked for.
    used: AtomicBool,
    /// See [`Code::came`].
    came: AtomicU64,
    /// Links between it and others of its run go by gates, as somebody may be there who has not found both. Under the cache's lock.
    bent: AtomicBool,
    /// Of its words, or 0 if it is not known.
    digest: AtomicU64,
}

/// No page has this address.
const NOWHERE: u64 = u64::MAX;

impl Code {
    /// The page is in no run: whoever wants to go there asks for it with a walk.
    pub(crate) const ASLEEP: u32 = NONE;
    /// Whoever has found it may go there, as nobody has marks.
    pub(crate) const OPEN: u32 = NONE - 1;

    /// Nobody's.
    pub(crate) const fn new() -> Code {
        Code {
            life: AtomicU32::new(1),
            ctx: AtomicU32::new(0),
            frame: AtomicU64::new(0),
            va_page: AtomicU64::new(NOWHERE),
            run: AtomicU32::new(Code::ASLEEP),
            starts: AtomicPtr::new(ptr::null_mut()),
            used: AtomicBool::new(false),
            came: AtomicU64::new(Moment::PAST.0),
            bent: AtomicBool::new(false),
            digest: AtomicU64::new(0),
        }
    }

    pub(crate) fn life(&self) -> u32 {
        step();
        self.life.load(Ordering::SeqCst)
    }

    /// Where the page is good for, and the `life` that says so. `None`: nowhere.
    pub(crate) fn place(&self) -> Option<(u32, Key)> {
        let life = self.life();
        if !life.is_multiple_of(2) {
            return None;
        }
        let place = self.last_place()?;
        // What was read is not from a later life, if this one still is.
        fence(Ordering::Acquire);
        (self.life() == life).then_some((life, place))
    }

    /// The same, or where a page that goes was good for last. `None` once its number is free.
    pub(crate) fn last_place(&self) -> Option<Key> {
        step();
        let va_page = self.va_page.load(Ordering::Acquire);
        (va_page != NOWHERE).then(|| {
            step();
            let frame = self.frame.load(Ordering::Acquire);
            step();
            let ctx = Ctx(self.ctx.load(Ordering::Acquire));
            Key {
                frame,
                va_page,
                ctx,
            }
        })
    }

    /// Where the page will be good for, once it [stands](Code::stand).
    pub(crate) fn set_place(&self, place: &Key) {
        assert!(!self.life().is_multiple_of(2), "a page moved as it stood");
        step();
        self.frame.store(place.frame, Ordering::Release);
        step();
        self.ctx.store(place.ctx.0, Ordering::Release);
        step();
        self.va_page.store(place.va_page, Ordering::Release);
    }

    /// The page stands from now on.
    pub(crate) fn stand(&self) {
        step();
        let life = self.life.fetch_add(1, Ordering::SeqCst);
        assert!(!life.is_multiple_of(2), "a number was given twice");
    }

    /// The page stands no more. Whoever holds its lock says so, once.
    pub(crate) fn go(&self) {
        step();
        let life = self.life.fetch_add(1, Ordering::SeqCst);
        assert!(life.is_multiple_of(2), "a page went twice");
    }

    /// The page is good for no place, and its number nobody's.
    pub(crate) fn clear_place(&self) {
        if self.life().is_multiple_of(2) {
            self.go();
        }
        step();
        self.va_page.store(NOWHERE, Ordering::Release);
        self.set_run(Code::ASLEEP);
        step();
        self.starts.store(ptr::null_mut(), Ordering::Release);
        self.used.store(false, Ordering::Relaxed);
        self.set_came(Moment::PAST);
        self.set_bent(false);
        self.set_digest(None);
    }

    pub(crate) fn run(&self) -> u32 {
        step();
        self.run.load(Ordering::Acquire)
    }

    /// Who reads it sees all that was written before: marks that were taken, or units that are gone.
    pub(crate) fn set_run(&self, run: u32) {
        step();
        self.run.store(run, Ordering::Release);
    }

    /// Where its units can be entered from now on. Those that were there before are to stay until every vCPU has been quiet.
    pub(crate) fn publish(&self, starts: &Starts) {
        step();
        self.starts.store(starts.share(), Ordering::Release);
    }

    /// Where its units can be entered.
    ///
    /// # Safety
    ///
    /// They are of no use after the next `quiet` of this vCPU, which is not away.
    pub(crate) unsafe fn starts(&self) -> Entries<'_> {
        step();
        let starts = NonNull::new(self.starts.load(Ordering::Acquire));
        // SAFETY: by the caller's word, as whoever publishes others keeps these for so long.
        starts.map_or(Entries::NONE, |starts| unsafe { Starts::read(starts) })
    }

    /// When the page last came to its run. Before all were quiet since, somebody may be in the run who has not found it. This is
    /// for whoever has the cache's lock.
    pub(crate) fn came(&self) -> Moment {
        Moment(self.came.load(Ordering::Relaxed))
    }

    /// Notes whether it is so. Whether it was.
    pub(crate) fn set_bent(&self, bent: bool) -> bool {
        self.bent.swap(bent, Ordering::Relaxed)
    }

    pub(crate) fn set_came(&self, moment: Moment) {
        self.came.store(moment.0, Ordering::Relaxed);
    }

    /// The digest of its words. It tells where to look for units, and not whether they are right.
    pub(crate) fn digest(&self) -> Option<PageDigest> {
        let digest = self.digest.load(Ordering::Relaxed);
        (digest != 0).then_some(PageDigest(digest))
    }

    /// The same for whoever has no lock, if the page still is the one that had `life`.
    pub(crate) fn digest_in(&self, life: u32) -> Option<PageDigest> {
        step();
        let digest = self.digest()?;
        // What was read is not from a later life, if this one still is.
        fence(Ordering::Acquire);
        (self.life() == life).then_some(digest)
    }

    pub(crate) fn set_digest(&self, digest: Option<PageDigest>) {
        step();
        // `Release`: whoever reads it sees that an earlier life is over.
        self.digest
            .store(digest.map_or(0, |digest| digest.0), Ordering::Release);
    }

    /// Notes that somebody came here. Mostly somebody has, and then the line stays with whoever else reads it.
    pub(crate) fn is_used(&self) {
        if !self.used.load(Ordering::Relaxed) {
            self.used.store(true, Ordering::Relaxed);
        }
    }

    /// Whether anybody did since this was asked last.
    pub(crate) fn was_used(&self) -> bool {
        self.used.swap(false, Ordering::Relaxed)
    }
}
