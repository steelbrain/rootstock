//! Instruction tests: what a real ARM chip did with an instruction, and whether another
//! implementation does the same.
//!
//! This is the interface an implementation takes part through: it runs a few words on a [`State`]
//! and a [`Window`] of memory, as a [`Machine`]. The cases and the comparer build on it.

#![deny(unsafe_code)]

pub mod answers;
pub mod block;
pub mod case;
#[cfg(all(any(target_os = "linux", target_os = "macos"), target_arch = "aarch64"))]
#[allow(unsafe_code, reason = "it runs words as they are")]
pub mod chip;
pub mod compare;
pub mod forms;
#[cfg(all(any(target_os = "linux", target_os = "macos"), target_arch = "aarch64"))]
pub mod found;
pub mod halves;
pub mod places;
pub mod random;
pub mod sha512;
pub mod table;
pub mod values;

/// The guest address of every case's window. No system a case runs on has anything of its own there.
pub const WINDOW_AT: u64 = 0x100_0000_0000;

/// The guest address of a case's first word: what [`State::pc`] is before it runs. The words are
/// not in the window, but near enough for a literal load to reach it. A case does not read them as
/// data.
pub const CODE_AT: u64 = 0x100_0000_8000;

/// The bytes of a window: one page of the guest.
pub const WINDOW_BYTES: usize = 16384;

/// The registers of an ARM CPU at EL0.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct State {
    /// X0 to X30.
    pub x: [u64; 31],
    /// The stack pointer of the current level.
    pub sp: u64,
    /// The address of the next instruction.
    pub pc: u64,
    /// N, Z, C and V in bits 31 to 28, as in the NZCV register. The others are zero.
    pub nzcv: u32,
    /// V0 to V31, the lowest element in the lowest bits.
    pub v: [u128; 32],
    /// Rounding, flush to zero and default NaN, as in the FPCR register.
    pub fpcr: u32,
    /// The cumulative exceptions and saturation, as in the FPSR register.
    pub fpsr: u32,
}

/// The memory of a case. An access outside it faults.
#[derive(Debug)]
pub struct Window<'a> {
    /// The guest address of its first byte: [`WINDOW_AT`].
    pub at: u64,
    /// Its contents, which the run changes in place.
    pub bytes: &'a mut [u8; WINDOW_BYTES],
}

/// How a run of a few words ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// It went past the last word, or branched out of the words. [`State::pc`] says where to.
    Done,
    /// The word at [`State::pc`] is undefined.
    Undefined,
    /// The instruction at [`State::pc`] accessed memory outside the window. The registers are what
    /// they were before it, but a load of a pair may have changed those that it loads and has no address in, and a store may
    /// have written the part inside.
    Fault {
        /// The lowest address outside the window that it accessed.
        va: u64,
        /// Whether it was a store. An atomic counts as one.
        write: bool,
    },
    /// The instruction at [`State::pc`] is one that asks the level above, such as SVC or BRK, or
    /// an access that ARM wants aligned: the syndrome ARM would give in ESR. Of an access that is
    /// the class, IL, WnR and DFSC; its other bits are 0.
    Exception(u32),
    /// The run took too long and was ended. The state and the memory mean nothing. No case is recorded
    /// with it, so an implementation that hangs fails the case.
    Endless,
}

/// An implementation of A64 that takes part in the tests.
pub trait Machine {
    /// Runs `words`, one instruction or a short sequence, which stand at [`State::pc`], from the
    /// state and memory given, and leaves there what they are afterwards.
    ///
    /// The run ends as soon as the next instruction is not one of `words`.
    fn run(&mut self, words: &[u32], state: &mut State, memory: &mut Window<'_>) -> Outcome;

    /// Whether a vector load that faults behind other instructions may have changed the registers it
    /// loads, as ARM allows and a real chip does.
    fn loads_in_part(&self) -> bool {
        false
    }
}

/// What happens to a run from outside.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Disturbance {
    /// An interrupt after this many host instructions.
    Interrupt(u32),
    /// The same, and then again and again, each time after one more. The run goes on where it was interrupted as
    /// if it had just come there. With an even number, code of its own begins there, and with an odd one it goes on in
    /// the code that it was in where it can.
    Interrupts(u32),
    /// Every access to the window faults once, and works when it is tried again.
    Faults,
    /// The same for each page of 4 KiB that an access touches: one over the end of a page faults twice, the
    /// second time with a half of it done.
    Pages,
    /// An interrupt after this many host instructions, that the run comes back from with other registers, at the same instruction: a
    /// debugger may have written them.
    Changes(u32),
}

/// A [`Machine`] that can be disturbed while it runs, as by an interrupt of a real one or by a page that
/// is not there yet.
pub trait Disturbed: Machine {
    /// Runs `words` as [`Machine::run`] does, with a disturbance. Each time it takes effect, `seen` gets
    /// the registers and the window as the system that handles it would find them. After [`Disturbance::Changes`] the run goes on
    /// with the registers that `seen` leaves.
    ///
    /// A run that ends before the interrupt never calls `seen`. What a system may lose on the way there and back,
    /// by docs/interfaces/rules.md, the machine overwrites.
    fn run_disturbed(
        &mut self,
        words: &[u32],
        state: &mut State,
        memory: &mut Window<'_>,
        disturbance: Disturbance,
        seen: &mut dyn FnMut(&mut State, &[u8; WINDOW_BYTES]),
    ) -> Outcome;
}
