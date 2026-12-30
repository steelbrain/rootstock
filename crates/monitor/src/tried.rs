//! Whether a vCPU gets on: whether it comes back from an access that faulted to the same one, again and again.
//!
//! What a fault finds out may be right and yet change nothing, and then the vCPU does the same access for ever, takes its interrupts, and nobody hears of
//! it. So that is counted, and the log has a line of it. The monitor does nothing else about it, but that one with checks ends the machine.

/// So often in a row it is the same access before its registers are looked at, and again so often with all of them the same. A loop that goes over
/// pages which somebody takes away behind it changes some.
const MANY: u32 = 1000;

/// The last access of a vCPU that faulted and is to be tried again.
#[derive(Default)]
pub(crate) struct Tried {
    /// The host address of the instruction, and what it accesses.
    at: (u64, u64),
    times: u32,
    registers: [u64; 16],
}

impl Tried {
    /// The vCPU goes back to an access. True once, if it doesn't get on.
    pub(crate) fn again(&mut self, at: (u64, u64), registers: impl FnOnce() -> [u64; 16]) -> bool {
        if self.at != at {
            (self.at, self.times) = (at, 1);
            return false;
        }
        self.times = self.times.saturating_add(1);
        if self.times < MANY {
            return false;
        }
        let now = registers();
        if self.times == MANY || self.registers != now {
            (self.registers, self.times) = (now, MANY);
        }
        self.times == 2 * MANY
    }

    /// The ARM system hears of an access, or it is done.
    pub(crate) fn gets_on(&mut self) {
        self.times = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How often of so many times it is said.
    fn said(tried: &mut Tried, times: u32, mut registers: impl FnMut(u32) -> u64) -> usize {
        let again = |n| tried.again((1, 2), || [registers(n); 16]);
        (0..times).map(again).filter(|&said| said).count()
    }

    #[test]
    fn a_vcpu_that_does_the_same_access_for_ever_is_told_of_once() {
        let mut tried = Tried::default();
        assert_eq!(said(&mut tried, 2 * MANY - 1, |_| 7), 0);
        assert_eq!(said(&mut tried, 10 * MANY, |_| 7), 1);
    }

    #[test]
    fn one_that_gets_on_is_not_told_of() {
        let mut tried = Tried::default();
        assert_eq!(said(&mut tried, 10 * MANY, |n| u64::from(n / MANY)), 0);
        for _ in 0..10 {
            tried.gets_on();
            assert_eq!(said(&mut tried, MANY, |_| 7), 0);
        }
        for _ in 0..10 * MANY {
            assert!(!tried.again((1, 2), || [7; 16]));
            assert!(!tried.again((3, 2), || [7; 16]));
        }
    }
}
