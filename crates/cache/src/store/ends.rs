//! What the last runs with a file came to where their room was short: one number each, which means something to whoever keeps the room alone.
//! It stands in the head, so that the next run can read it before it has any memory to share out.
//!
//! It is good for a machine of the same size, and says nothing of any other. Lost or wrong, it costs room.

use super::Head;
use super::ring::Ring;
use image::reader::{Reader, Short};

/// So many runs are told of.
const RUNS: usize = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ends {
    /// The size of the machine.
    size: u64,
    /// The newest first. 0: there were fewer.
    last: [u16; RUNS],
}

impl Ends {
    pub(super) const LEN: usize = 8 + 2 * RUNS;

    /// What a file has whose first two blocks begin like this. It allocates nothing.
    #[must_use]
    pub fn in_heads(heads: [&Head; 2]) -> Ends {
        Ring::newest(heads).unwrap_or_default()
    }

    /// Those of a machine of this size, the newest first.
    pub fn of(&self, size: u64) -> impl Iterator<Item = u16> {
        let is_its = self.size == size;
        self.last.into_iter().filter(move |&end| is_its && end != 0)
    }

    /// This run's, in place of what it said `before` if it did.
    pub(super) fn say(&mut self, size: u64, end: u16, before: bool) {
        if self.size != size {
            *self = Ends {
                size,
                last: [0; RUNS],
            };
        } else if !before {
            self.last.rotate_right(1);
        }
        self.last[0] = end;
    }

    pub(super) fn bytes(&self) -> impl Iterator<Item = u8> {
        let last = self.last.into_iter().flat_map(u16::to_le_bytes);
        self.size.to_le_bytes().into_iter().chain(last)
    }

    pub(super) fn read(from: &mut Reader<'_>) -> Result<Ends, Short> {
        let size = u64::from_le_bytes(from.array()?);
        let mut last = [0; RUNS];
        for end in &mut last {
            *end = u16::from_le_bytes(from.array()?);
        }
        Ok(Ends { size, last })
    }
}
