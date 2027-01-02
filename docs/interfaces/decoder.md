# 4. Decoder (`a64`) and instruction tests (`a64-tests`)

```rust
pub fn decode(word: u32) -> Inst;             // never fails: Inst::Undefined
/// Copy, at most 16 bytes. Grouped by meaning, with an operation enum inside each group.
pub enum Inst { /* ... */ Sve(u32), Sme(u32), Amx(u32), Undefined(u32) }
pub struct Reg(pub u8);                       // 0-30; 31 is SP, 32 is ZR, so an operand says which it is
pub struct V(pub u8);
pub struct SysReg(pub u16);                   // op0:op1:CRn:CRm:op2 as in the encoding, bits 20..5; named constants
impl Inst {
    pub fn flow(&self) -> Flow;               // Next, Jump(i64), Cond(i64), Call(i64), JumpReg, CallReg, Ret, Exception
    pub fn uses(&self) -> Mask; pub fn defs(&self) -> Mask;   // X0-X30, SP, V0-V31, and each of N Z C V
    pub fn conditions(&self) -> u16;          // the conditions read, by number; ADC and SBC count as Cs
    pub fn access(&self) -> Option<Access>;   // bytes, load or store, write-back, ordered, as-user; None: cannot fault on data
                                              // DC ZVA: 64 bytes (`ZVA_BYTES`), so the guest's DCZID_EL0 says 64. DC and IC by address: 0
    pub fn need(&self) -> Need;               // LSE, PAuth, FP16, ...: undefined where the guest's ID registers lack it
}
```
Immediates and offsets are resolved, in bytes. **Displacements are relative; the decoder never needs an address.** Aliases are the base operation. SYS, TLBI, DC, IC and AT are one
variant with a helper that names the operation.

**The tests** hold any implementation to what a real ARM chip did, through one trait:

```rust
pub const WINDOW_AT: u64 = 0x100_0000_0000;                                     // the window's guest address
pub const CODE_AT: u64 = 0x100_0000_8000;                                       // the words', outside the window, where a literal load reaches it
pub struct State { pub x: [u64; 31], pub sp: u64, pub pc: u64, pub nzcv: u32, pub v: [u128; 32], pub fpcr: u32, pub fpsr: u32 }
pub struct Window<'a> { pub at: u64, pub bytes: &'a mut [u8; 16384] }            // an access outside it faults
pub enum Outcome { Done, Undefined, Fault { va: u64, write: bool }, Exception(u32), Endless }   // Exception with ESR's syndrome; Endless: took too long, so it is wrong
pub trait Machine { fn run(&mut self, words: &[u32], state: &mut State, memory: &mut Window<'_>) -> Outcome; }   // a word, or a short sequence
```

`answers::recording(group)` is what an M3 answered to some 30 cases of each encoding, in the groups integer, memory, float and vector. `compare::compare(&mut machine, recording, &table, wanted)`
runs them on a `Machine` and says for each encoding how many came out otherwise, with the first as text, and how many the machine calls undefined. The cases are made from the encoding's name and
a number, so the file holds answers alone: a change to how they are made needs a new recording (`record`, on an ARM Mac), and a test says so. Recording holds `uses`, `defs` and `access` to the chip too.

**Blocks** hold what a translator does between instructions: flags kept in EFLAGS or dropped, pairs done as one, branches, loops, the return stack. `block::Maker::block(kind, number)` makes a program of
4 to about 45 instructions that share some registers, with loops, calls and accesses to the window. `block::trace` runs its instructions one at a time, and the recording has a hash of each trace as the chip
made it, over the registers after every instruction. So a machine whose trace has that hash knows every state in between, and `compare_blocks` holds the block as a whole to it. A block that comes out otherwise
is told without the instructions that the mistake does not need. `compare_disturbed` also interrupts it after each host instruction in turn, and again and again in one run, or has each access fault once, and once for each page of 4 KiB:
what is found then must be the state between two instructions. What a unit must not count on afterwards is overwritten: the upper halves of `ymm`, which the way in then has to clear ([section 9](rules.md), rule 2), and `k0` to `k7`; and, by the runtime of every build with debug assertions, the places in `Vcpu` of registers that the unit has in the host's. `compare_program` does all of
this with any `Case`. A `Machine` takes part in that as `Disturbed`:

```rust
pub enum Disturbance { Interrupt(u32), Interrupts(u32), Faults, Pages }          // after so many host instructions, once or often; every access once, or once for each page
pub trait Disturbed: Machine {
    fn run_disturbed(&mut self, words: &[u32], state: &mut State, memory: &mut Window<'_>, by: Disturbance, seen: &mut dyn FnMut(&State, &[u8; 16384])) -> Outcome;
}
```
