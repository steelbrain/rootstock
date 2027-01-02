//! The places in the vCPU of the registers that a unit has in the host's.
//!
//! No code may count on what is there but where it put it there itself. Yet mostly it holds the right value: the
//! runtime stores every register whenever the vCPU leaves a unit. So a unit that reads an old place by mistake
//! goes wrong once in millions of times. With debug assertions, the runtime takes that luck away before it enters
//! one: the places hold what the code left there, or rubbish where a unit starts.
//!
//! In one case the runtime's own filling counts as well: where it puts a vCPU into the middle of a unit. That is what the
//! row's `enter` is a promise of, and the code behind the row may be some that knows a register to be in its place. It
//! holds until the vCPU leaves the unit the next time. What is in the places then is again only what the code left.

use alloc::boxed::Box;

use cache::Origin;
use state::{Cpu, Flags, Plan, to_arm};
use unit::{FlagsAt, Home};

use crate::Frame;

/// What translated code last left in the vCPU, before the runtime stored the host's registers there.
pub(crate) struct Slots(Option<Box<Left>>);

struct Left {
    x: [u64; 32],
    v: [[u64; 2]; 32],
    flags: Flags,
}

/// No address, and no number that a program is likely to work with.
const fn rubbish(register: usize) -> u64 {
    0x5bad_0bad_0bad_0b00 | register as u64
}

impl Slots {
    pub(crate) const NONE: Slots = Slots(None);

    /// Takes what is in the vCPU's places now for what a unit may find there. So this is called when code has just left, before the
    /// runtime stores anything, and when the runtime puts the vCPU into the middle of a unit.
    pub(crate) fn note(&mut self, cpu: &Cpu) {
        let left = self.0.get_or_insert_with(|| {
            Box::new(Left {
                x: [0; 32],
                v: [[0; 2]; 32],
                flags: Flags::CLEAR,
            })
        });
        left.x[..31].copy_from_slice(&cpu.x);
        left.x[31] = cpu.sp;
        (left.v, left.flags) = (cpu.v, cpu.flags);
    }

    /// The vCPU goes on with `frame`, in the unit of `origin`.
    ///
    /// Not for code outside of units, where an interrupt may have stopped it: that may load a register from its place, and a
    /// stub may have been called with one there (docs/interfaces/state.md, section 3). It goes on step by step, and so comes here again
    /// at the start of the next unit.
    pub(crate) fn spoil(&self, cpu: &mut Cpu, frame: &Frame, plan: &Plan, origin: &Origin) {
        let starts = frame.rip == origin.start;
        let at = origin.row.flags;
        let map = origin.map.map(|homes| homes.map());
        if !matches!(at, FlagsAt::Saved | FlagsAt::SavedAnd(_)) {
            if starts {
                cpu.flags = Flags::from_arm(!to_arm(at, cpu.flags, frame.eflags));
            } else if let Some(left) = &self.0 {
                cpu.flags = left.flags;
            }
        }
        // Every unit starts in the plan, and other units come there with old values in all these places.
        let old = match &self.0 {
            _ if map.is_none() && starts => None,
            Some(left) => Some(left),
            None => return,
        };
        let map = map.as_ref().unwrap_or(&plan.map);
        for (at, home) in map.x.iter().enumerate() {
            if *home != Home::Slot {
                let slot = cpu.x.get_mut(at).unwrap_or(&mut cpu.sp);
                *slot = old.map_or(rubbish(at), |old| old.x[at]);
            }
        }
        for (at, home) in map.v.iter().enumerate() {
            if *home != Home::Slot {
                cpu.v[at] = old.map_or([rubbish(at); 2], |old| old.v[at]);
            }
        }
    }
}
