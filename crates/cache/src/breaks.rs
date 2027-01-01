//! The addresses where some vCPU has a breakpoint in one of its registers, for units with [`Ctx::POINTS`].
//!
//! A unit is for every vCPU, and a breakpoint for one alone. So a unit of that context ends in front of each address where any vCPU has
//! one, and nothing leads to a unit that begins there without asking: no link and no lookup table. Each vCPU comes to its own runtime there,
//! which knows whether it is to stop. Units of other contexts know nothing of this.
use alloc::boxed::Box;
use core::ops::RangeInclusive;

use unit::{Ctx, Words};

use crate::moments::Dropped;
use crate::{Cache, Inner, Key, PAGE, Why, slots_of};

/// So many each vCPU can have.
pub const BREAKPOINTS: usize = 2;

/// Those of each vCPU that it had last. `None` also for a register that it doesn't use.
pub(crate) type Breaks = Box<[[Option<u64>; BREAKPOINTS]]>;

impl Cache {
    /// Vcpu `cpu` has its breakpoints at these addresses now, and none elsewhere. From its next [`Cache::quiet`] on it comes to no unit with
    /// [`Ctx::POINTS`] that goes past one of them.
    pub fn break_at(&self, cpu: usize, breakpoints: [Option<u64>; BREAKPOINTS]) {
        let mut inner = self.inner.lock();
        let is_known =
            |inner: &Inner, pc| inner.breaks.iter().flatten().any(|&its| its == Some(pc));
        let new = breakpoints.map(|pc| pc.filter(|&pc| !is_known(&inner, pc)));
        inner.breaks[cpu] = breakpoints;
        for pc in new.into_iter().flatten() {
            // Before the units go: one that is being made knows nothing of this yet, and is refused.
            inner
                .recent
                .note(self.moments.next(), Dropped::Mapping(pc..=pc));
            let with = |key: &Key| key.ctx.has(Ctx::POINTS) && word_of(key, pc).is_some();
            let keys = inner.pages.keys().filter(|key| with(key));
            let keys: alloc::vec::Vec<Key> = keys.copied().collect();
            for key in keys {
                let Some(word) = word_of(&key, pc) else {
                    continue;
                };
                let slots = inner.pages.get(&key).map(|page| slots_of(&page.starts));
                let mut slots = slots.unwrap_or_default();
                slots.retain(|&slot| inner.placed.of(slot).notes().source.uses(word));
                if !slots.is_empty() {
                    self.cut(&mut inner, key, Some(&slots), Why::Split);
                }
            }
        }
    }

    /// Adds to `to` the words of a page that its units are to end in front of for this.
    pub fn breaks(&self, key: &Key, to: &mut Words) {
        if key.ctx.has(Ctx::POINTS) {
            let inner = self.inner.lock();
            let all = inner.breaks.iter().flatten().flatten();
            all.filter_map(|&pc| word_of(key, pc))
                .for_each(|word| to.add(word));
        }
    }
}

impl Inner {
    /// Whether a vCPU in this context asks at an address each time that it comes there: something there is for a debugger.
    pub(crate) fn asks_at(&self, ctx: Ctx, pc: u64) -> bool {
        ctx.has(Ctx::SINGLE_STEP)
            || ctx.has(Ctx::POINTS) && self.breaks.iter().flatten().any(|&its| its == Some(pc))
    }
}

/// The word of a page that is at an address.
fn word_of(key: &Key, pc: u64) -> Option<u32> {
    let len = if key.frame & 1 == 0 { PAGE } else { 4096 };
    let its: RangeInclusive<u64> = key.va_page..=key.va_page | (len - 1);
    its.contains(&pc).then(|| (pc - key.va_page) as u32 / 4)
}
