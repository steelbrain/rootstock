//! For tests that decide in which order the vCPUs take their steps: each is a thread, and one runs at a time. Whoever
//! is about to do what others may see, or to see what they did, asks first. Without the feature `orders`, nobody is
//! asked.

#[cfg(feature = "orders")]
mod asked {
    use core::sync::atomic::{AtomicPtr, Ordering};

    static ASKED: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

    static FEW: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

    /// Has every step ask `whom`, in all threads, for good, and whoever has two ways for few things and for many ask `few` how
    /// many are few.
    pub fn ask(whom: fn(), few: fn() -> usize) {
        FEW.store(few as *mut (), Ordering::Relaxed);
        ASKED.store(whom as *mut (), Ordering::Relaxed);
    }

    /// So many are few: `usual`, unless somebody is asked.
    pub(crate) fn few(usual: usize) -> usize {
        let whom = FEW.load(Ordering::Relaxed);
        if whom.is_null() {
            return usual;
        }
        // SAFETY: `ask` stored a function of this type, and nothing else is ever stored.
        let whom: fn() -> usize = unsafe { core::mem::transmute(whom) };
        whom()
    }

    pub(crate) fn is_asked() -> bool {
        !ASKED.load(Ordering::Relaxed).is_null()
    }

    /// How many places a table gets that has `usual` of them: enough for any history. A new cache is made for each of some million orders, and
    /// to clear and give back the usual tables took a sixth of an order's time.
    pub(crate) fn room(usual: usize) -> usize {
        if is_asked() {
            usual.min(1 << 10)
        } else {
            usual
        }
    }

    pub(crate) fn step() {
        #[cfg(test)]
        super::between::step();
        let whom = ASKED.load(Ordering::Relaxed);
        if !whom.is_null() {
            // SAFETY: `ask` stored a function of this type, and nothing else is ever stored.
            let whom: fn() = unsafe { core::mem::transmute(whom) };
            whom();
        }
    }
}

#[cfg(feature = "orders")]
pub use asked::ask;
#[cfg(feature = "orders")]
pub(crate) use asked::{few, is_asked, room, step};

/// For the tests here, which are one thread: what others do at a step of its.
#[cfg(all(test, feature = "orders"))]
pub(crate) mod between {
    extern crate std;

    use std::boxed::Box;
    use std::cell::RefCell;

    /// Says whether it could: not where the thread has a lock that it needs.
    type Act = Box<dyn FnMut() -> bool>;

    std::thread_local! {
        static NEXT: RefCell<Option<(usize, Act)>> = const { RefCell::new(None) };
    }

    /// Has `act` come behind so many of this thread's steps, or at the first one after them where it can.
    pub(crate) fn act_after(steps: usize, act: Act) {
        NEXT.set(Some((steps, act)));
    }

    /// Whether it has come. It doesn't any more.
    pub(crate) fn has_acted() -> bool {
        NEXT.take().is_none()
    }

    pub(super) fn step() {
        // Its own steps are nobody's.
        let Some((steps, mut act)) = NEXT.take() else {
            return;
        };
        if steps > 0 {
            NEXT.set(Some((steps - 1, act)));
        } else if !act() {
            NEXT.set(Some((0, act)));
        }
    }
}

#[cfg(not(feature = "orders"))]
#[inline(always)]
pub(crate) const fn step() {}

/// Whether somebody is.
#[cfg(not(feature = "orders"))]
#[inline(always)]
pub(crate) const fn is_asked() -> bool {
    false
}

/// So many are few.
#[cfg(not(feature = "orders"))]
pub(crate) const fn few(usual: usize) -> usize {
    usual
}

/// How many places a table gets that has `usual` of them.
#[cfg(not(feature = "orders"))]
pub(crate) const fn room(usual: usize) -> usize {
    usual
}
