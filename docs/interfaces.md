# Interfaces

How the parts of the translator meet. A change here is a commit of its own, read by whoever works on either side of the call. Everything else inside a crate is
free to change. **Bold** marks the rules that everything else leans on.

## 1. The whole in ten lines

For a whole system, QEMU starts a KVM virtual machine whose one program is the **monitor**. The guest's memory is the VM's memory. The monitor runs in ring 0, turns ARM code into x86-64
code with the **translator**, and lets it run on the CPU: ARM programs (EL0) in ring 3, the ARM kernel (EL1) in ring 0. A guest address is used as it is, so an ARM
load is one x86 load. The x86 page tables are filled by the monitor from the ARM ones, page by page, when first touched. Devices stay in QEMU.

For a single program the same translator and runtime work in an ordinary Linux process, `run-user`, which also answers its system calls; the tests use it too.
On an arm64 host nothing is translated: `inplace` replaces only the instructions that the CPU lacks ([arm64-host.md](arm64-host.md)).

## 2. Crates

| Crate | Owns | `no_std` |
|---|---|---|
| `a64` | ARM word to typed instruction; what it reads, writes, and whether it can fault | yes |
| `unit` | What passes from the translator to the cache and the monitor: `Unit` and all it is made of, `Ctx`, `SpaceId`, the ids of runtime entries. And what the translator is told of a page beside its words: `Hints`, `Peek`. No logic but a structure check | yes, `alloc` |
| `state` | The guest CPU in memory, the register plan, flags forms | yes |
| `el1` | What a CPU does between programs and a kernel: system registers and where a vCPU keeps each, exceptions, timers, PSCI; what an access may end in (`Fault`, `Leaf`). Pure logic | yes |
| `xlate` | Instructions in, a `Unit` out: x86 bytes, entries, side table, relocations. `Maker` has the settings of one machine | yes, `alloc` |
| `by-hand` | What a unit leaves to Rust: rare instructions, and the loads and stores that must not be done in it. `Translator`, which is that and `xlate` as the runtime asks for them | yes, `alloc` |
| `image` | A unit as bytes, as the cache and the translation file have it, and several units as one | yes, `alloc` |
| `made-of` | For build scripts: the digest of all sources that a crate is made of, its own and those of each crate that it depends on | no |
| `cache` | Units placed in memory: keys, lookup tables, links, dropping, reuse of space; the translation file | yes, `alloc` |
| `runtime` | The loop around units: finds, makes, links and enters them, does what stubs ask for, turns faults and interrupts into the exact ARM state. The `Host` and `Translate` traits | yes, `alloc` |
| `mmu` | Reading ARM page tables; each vCPU's x86 tables that stand for them; what a TLBI drops, and the wait for it. Pure logic over a trait for the machine | yes |
| `aes` | The AES engine of the `vmapple` board as macOS uses it: its registers, its commands, the cipher | yes |
| `suspend` | The state of a machine as bytes: out of one monitor, and into another. Pure logic | yes |
| `gic` | GICv3 distributor, redistributors, CPU interface. Pure logic | yes |
| `regret` | Which bounds throw something away, and in a monitor that counts: how often that was needed again, and what it cost. `cache`, `mmu` and `runtime` tell it; without the feature `counts` every call is empty | yes |
| `inplace` | For arm64 hosts ([how](arm64-host.md)): which instructions the host's CPU can't do, and what takes their place. Pure logic | yes |
| `monitor` | The program: start, x86 tables, vectors, system registers, exceptions, timers, all vCPUs, devices' exits | yes, own allocator |
| `monitor-arm64` | The same program for arm64 hosts, by `inplace` instead of the translator: start, page tables, copies of code and their stubs, all vCPUs | the program |
| `abi` | What QEMU (or `run-vm`) and the monitor share; writes the C header | yes |
| `linux-user` | What a static arm64 Linux program needs around its code: loading its file, its first stack, the answers to its system calls | no |
| `run-user` | Test host: a Linux process that runs units on given state and memory, and static ARM programs. On an arm64 host it runs them in place, by `inplace` | no |
| `run-vm` | Test host: a small KVM machine for the monitor, with a UART and a timer, no QEMU | no |
| `speed` | Small programs run by this CPU and translated from ARM, side by side: `cargo xtask speed` | the programs |
| `a64-tests` | Instruction cases, the recorder that runs them on a real ARM chip, the comparer | no |
| `litmus` | Litmus tests of the order of memory as data: what each vCPU runs, and which outcomes ARM forbids | yes |
| `bare` | Small ARM programs without an operating system, for `run-vm` and QEMU, and what a real ARM chip made of them | the library, yes |
| `disk` | One read of a virtual machine's disk, taken apart by time: a driver for `bare`, and a program for x86-64 beside it | the library, yes |
| `run-hv` | Runs `bare` on an ARM Mac's own CPU, under Apple's hypervisor | no |

**What a unit is made by** is `xlate` and `image` with the crates that these depend on: `a64`, `unit`, `state`, `el1` and `gic`. Nothing else has a say in its bytes but the ARM words, what the translator is told of the page, for which it is right in any case, and the settings in `Maker`.
So these two depend on no crate that has to do with where a unit lies or how it is run: not on `runtime`, `cache`, `mmu` or the monitor. An address or an offset from there gets into a unit by a `Reloc` alone, which is filled in when it is placed, or it is a setting. The translation file goes by this: it keeps what was made by the same sources and settings, whatever
else has changed (section 7).

`mmu`, `gic`, `cache` and `a64` have no unsafe entry to hardware, so their tests run in an ordinary process on any host.

## 3. Register plan and state (`state`)

**Host registers while ARM code runs:**

| Host | Holds |
|---|---|
| `rsp` | The return stack: pairs of (ARM return address, host return address). Never an ARM value. One stack for EL0 and another for EL1 (rule 5). All interrupt vectors switch stacks, so it needs no room below it |
| `rbp` | `&Cpu + 128` |
| `rax`, `rcx`, `rdx` | Scratch inside one ARM instruction |
| 8 of the other 11 | ARM registers, as the `Plan` says, wherever code goes from one unit to another |
| the last 3 | Nothing there. Inside a unit, the ARM registers that it uses most among the rest: the unit's **own** ones. On a wide machine (section 8) `r10` is none of them: it holds what is added to an ARM address |
| `xmm0`, `xmm14`, `xmm15`, and `k1` with AVX-512 | Scratch inside one ARM instruction. Upper halves of `ymm` too, and with AVX-512 all of `zmm`. Their 128 bits may pass something from one instruction to the next in a straight run, so whoever goes on in a unit gives all of `Frame.v` back |
| the other 13 `xmm` (29 with AVX-512) | ARM V registers, as the `Plan` says |
| `gs` base | The monitor's per-vCPU data. Translated code does not use it |
| `EFLAGS` | ARM flags, between a flag-setting instruction and its use, as the side table says. DF is 0. AC is the inverse of PAN in ring 0 (section 8) |
| `MXCSR` | Follows FPCR, and with FPCR.FZ also FPSR; set by a write of either. Its flags are part of FPSR. Exceptions are masked, but for those after which x86's answer is not ARM's (section 6) |

**No legacy SSE form anywhere.** Every vector instruction in units, ways, stubs and the monitor has a VEX or EVEX
prefix. On Intel's large cores each change between one that has none and one that has takes about 80 ns, from the first
instruction that writes more than 128 bits, be they zeros, up to a `vzeroupper`. That is measured on a 13th-generation
Core; Zen 4 has no such cost. SHA's instructions have no other form, so a `vzeroupper` comes before them, and no upper
half is in use there. Rust's code in an ordinary program is of the legacy form: `run-user` runs a `vzeroupper` on the way
out to it. The monitor's target has no vector registers for Rust. `a64_tests::places` holds units to this, and `cargo
xtask check` the inline assembly.

**So the ARM program's stay in the CPU while the monitor does something on a short way**, and whatever assembly there writes one gives all 256 bits back.
SHA's doesn't, so whoever hashes there does it behind `x86::keep_vectors`. `cargo xtask vm` looks for both in the built monitor (`xtask/src/kept.rs`).

```rust
/// One vCPU: three parts at fixed distances, so `rbp` reaches all of them in ring 0. The vCPUs lie one after the other in guest-physical memory.
#[repr(C)] pub struct Vcpu { pub cpu: Cpu, pub shown: Shown, pub private: Private }

/// The only part ring 3 can write.
#[repr(C, align(4096))]
pub struct Cpu {
    pub flags: Flags,                     // in the saved form of section 3.1; with `x` one byte of displacement from `rbp`
    pub x: [u64; 31], pub sp: u64,        // sp: the current one
    pub pc: u64,                          // valid outside translated code only
    pub v: [[u64; 2]; 32],
    pub scratch: [u64; 8],
    pub tpidr_el0: u64,
    pub fpcr: u32, pub fpsr: u32,
    pub excl_addr: u64, pub excl_val: [u64; 2],   // LDXR's address and what it read; u64::MAX: the monitor is open
    pub dit: u64,                         // PSTATE.DIT at EL0, as MRS has it; at EL1 it is with the rest in `Private`
    pub seconds: u32,                     // so many more jumps by the second lookup table until one leaves for the first to be written
    pub away: Apart<49>,                  // so that `qc` is 1296 bytes on: see below
    pub qc: [[u64; 2]; 8],                // FPSR.QC is set if any bit is; `Cpu::fpsr()` puts it together. Saturating instructions that follow each other take them in turns, as each waits for the last one at its place
    pub between: Apart<16>,               // so that `rounds` is 1552 bytes on
    pub rounds: [u64; 18],                // more of `scratch`, for all rounds of SHA-512 on a block (section 5)
    pub behind: Apart<4>,                 // so that `work` is 1728 bytes on
    pub work: [Work; 2],                  // ARM instructions of EL0 and EL1, and the stretches they came in: only units of a build with xlate's `work` count
}
/// Ring 3 can only read it.
#[repr(C, align(4096))]
pub struct Shown {
    pub apart: Apart<113>,                // the next is 904 bytes on: see below
    pub lookup: u64,                      // the address of the program's own table, for ring 3; ring 0's are in `Private`
    pub lookup_mask: u64,
    pub second: u64, pub second_mask: u64,   // the same of the second one (section 7)
    pub tpidrro_el0: u64,
    pub cntvct_offset: u64, pub cntvct_mul: u64,
    pub unfinished: u64,                  // not 0: the next `dsb` has maintenance to finish (section 9, rule 7)
}
/// Ring 3 has no address for it.
#[repr(C, align(4096))]
pub struct Private {
    pub apart: Apart<113>,                // as in `Shown`
    pub ctx: Ctx,
    pub pan: u64,                         // PSTATE.PAN, 0 or 1: the truth, which AC follows
    pub pending: u32,                     // work for the next runtime entry
    pub lookup: u64, pub lookup_mask: u64,
    pub tpidr_el1: u64,
    pub low_end: u64,                     // units do LDTR and STTR below it: 0 or 2^47, on a wide machine 2^48 (section 8)
    pub recalled: u64,                    // the page of EL1's last `ic ivau`, if no `dsb` came since (rule 8), or 1
    pub may_switch: u64,                  // 1: units of EL1 may note a write of a TTBR and go on, if PAN is set (section 8)
    pub switched: u64,                    // 1: one has, and the host has not seen to it yet
    pub ready: [Ready; 2],                // of EL0 and EL1: what a host needs to go there by itself (section 6)
    pub behind: Apart<51>,                // so that `regs` is 1424 bytes on
    pub regs: [u64; 256],                 // all other system registers, by `el1::Place`
}
/// `ctx`: what the level's current lookup table is for. `returns`: its `rsp`, or 0: only the runtime may enter code of that level.
#[repr(C)] pub struct Ready { pub ctx: Ctx, pub returns: u64 }
/// Read by one aligned 16-byte `vmovdqa` into a scratch register, and written by `lock cmpxchg16b`: two loads could pair one entry's
/// address with the next one's code.
/// Who has `host` by a load of its own as well, because it comes sooner from that one, compares it with that of the `vmovdqa` before going there.
#[repr(C, align(16))] pub struct Entry { pub pc: u64, pub host: u64 }  // an empty one holds an address of another entry: a branch may go to any address, odd ones too

/// Where each ARM register lives. Its number is part of every key and file.
pub struct Plan { pub id: u32, pub map: RegisterMap, pub features: Features }
pub struct RegisterMap { pub x: [Home; 32], pub v: [Home; 32] }  // of `unit`, as units have maps of their own
pub enum Home { Reg(u8), Slot, Smallest(u8) }   // Slot: its place in Cpu. Smallest: nowhere, it is the smallest byte in this register of the host, which a stop works out
```

**No two places of a `Vcpu` that units use are 1,024 bytes apart, or a multiple of that.** A Zen 4 gives a load what was stored last by the same base register with the same lower ten bits of displacement, and begins again
when it sees the mistake: 20 to 100 cycles, unless it has learned that for this very load. So the fields of `Shown` and `Private` begin where those of `Cpu` end, modulo 1,024, the places of `el1::Place` meet only V8 to V31, `Cpu::qc` V0 to V7, which are in registers on every host, `Cpu::rounds` V16 to V24 and places of theirs, and `Cpu::work` two of the vector registers and debug registers. Assertions
beside the types hold that. Accesses by another base register don't count, and a Core of the 13th generation has no such distance.

**One plan per machine**, chosen at its start: `Plan::for_macos` where `Boot.firmware` is at 1 MiB, as in Apple's virtual machines, and `Plan::new` for all others. The monitor's log has the plan's number. They differ in two of the eight ARM registers, X8 and X9 for X2 and X21, as Apple's compiler and GCC pass things in others. Translated code and stubs hold for one plan and never ask which. A unit may move registers about inside itself (loops, functions), but is entered and left in the plan, and its side
table tells where each register is in between. An instruction that needs more than the scratch registers (`cmpxchg16b`) first stores what is in the others to its place in `Cpu`, as a row of its own, and
goes on in a row whose map says so.

**What a unit has in a host register, its place in `Cpu` says nothing about**, whatever was stored there last. Outside of units there are two exceptions, where the place is the only copy and nobody may write to it:
- **On the way to ring 3 by `sysretq`**, which leaves its own value in SP's home. The host stores SP in its place before, and the code that `sysretq` goes to loads it from there. An interrupt may stop the vCPU in between.
- **In a stub that a unit calls with a register in its place**, as the map of the call's row says.

**A unit's own registers.** What a unit puts into them it takes from the vCPU and gives back there itself. For each part of the unit (all of it, a loop, 16 instructions or more between two borders, or 48 of a longer stretch without a branch if it has more vector registers than the plan has homes for) `xlate::maps` picks the
registers that have a home in it. A home that the plan gave to another register may be taken as well, if that pays for the two moves at each border. Then, at each place in the code:
- **A register is loaded where it is read before it is written**, and not at a border because the unit may want it later. A register that is written first is never loaded.
- **It is stored at a border if it may have changed since the last one**, or on the way into a loop that only reads it, so that it is not stored there each time round. A border is a call, a return, a branch out of the unit, a branch through a register that the
  unit doesn't know, and a stub that leaves it.
- **Behind a call the unit starts with the plan again**: the load comes in front of the first use, or on the way into the loop that has it. This is code of the return point, which belongs to the caller.
- **Where ways meet**, all of them bring the same registers: those with a home there that one of the ways has and that are read before they are written or a border comes. One that is written first comes along if the way that is taken most has it, so that it isn't stored for nothing. What else has changed is stored first.
- **What a conditional branch's target wants moved is moved before the branch**, if that is at most two stores or loads of registers' places in the vCPU: on both ways then, so that the way to the target is one jump and not two. More of them, and those towards the end of the program, are done on that way, in a piece at the unit's end.

So nothing about a unit's own registers is known to another unit, and links, drops and a callee that is translated again need no check for it. Rules 1 and 2 hold as they stand: the map of a row says for
every ARM register whether its value is in the host register or in the vCPU, at each host instruction, so faults, interrupts and `Row` need nothing new. **No register is taken for dead by the ABI**: a
temporary that a function leaves behind is stored at its border, since a debugger, a signal handler or code that is not a compiler's may read it.

**The virtual counter** is `(tsc * cntvct_mul >> 32) + cntvct_offset`. That is right only where the host's time stamp counter is stable. Where the host's Linux calls it unstable, KVM
moves each vCPU's as it is scheduled, the vCPUs drift apart by microseconds, and XNU panics on time that runs backwards. **So such a host is refused before the first instruction**, by the VMM, with a sentence that says what the user can look at: if the kernel's current clock source
(`/sys/devices/system/clocksource/clocksource0/current_clocksource`) is neither `tsc` nor a hypervisor's (`kvm-clock`, `hyperv_clocksource...`), or if `KVM_GET_TSC_KHZ` fails. The monitor refuses a CPU that doesn't say that its counter keeps its rate (CPUID 0x80000007, EDX bit 8), for a VMM that didn't look, so the VMM passes that bit on as KVM gives it. The bit is the CPU's word alone: it says nothing of a BIOS that has set the counters apart.
**Open:** a kernel that finds the counter wrong only while the machine runs. To run on such hosts at all the monitor would need a clock that never runs backwards, between vCPUs too.

### 3.1 Flags

```rust
/// Where NZCV is at some point of a unit.
pub enum FlagsAt { Saved, Borrow, Carry, Logic, FpCompare { swapped: bool }, SavedAnd(HostFlags) }
```
`Borrow`: in EFLAGS as x86's `cmp` leaves them (CF is the inverse of C). `Carry`: as `add` leaves them. `Logic`: C and V are 0. `state` has
`fn to_arm(at: FlagsAt, saved: u32, eflags: u64) -> u32`, its inverse `to_eflags`, and `fn from_arm(nzcv: u32) -> u32`, and nobody else interprets the saved form.

## 4. Decoder (`a64`) and instruction tests (`a64-tests`)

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
what is found then must be the state between two instructions. What a unit must not count on afterwards is overwritten: the upper halves of `ymm`, which the way in then has to clear (section 9, rule 2), and `k0` to `k7`; and, by the runtime of every build with debug assertions, the places in `Vcpu` of registers that the unit has in the host's. `compare_program` does all of
this with any `Case`. A `Machine` takes part in that as `Disturbed`:

```rust
pub enum Disturbance { Interrupt(u32), Interrupts(u32), Faults, Pages }          // after so many host instructions, once or often; every access once, or once for each page
pub trait Disturbed: Machine {
    fn run_disturbed(&mut self, words: &[u32], state: &mut State, memory: &mut Window<'_>, by: Disturbance, seen: &mut dyn FnMut(&State, &[u8; 16384])) -> Outcome;
}
```

## 5. Translator (`xlate`)

```rust
pub struct Request<'a> {
    pub words: &'a [u32],     // the ARM page (or a function that spans pages, when translating ahead of time)
    pub entry: u32,           // index to start from
    pub ctx: Ctx,
    pub tagged: &'a [u16],    // words that have met addresses with a tag, or zeros and infinities that x86 has another answer to
    pub ends: &'a Words,      // words of the page, a bit each, that its units are entered at already
    pub splits: &'a Words,    // words that end a unit wherever they are: a second version is entered there
    pub ways: Option<[&'a Words; 2]>, // the conditional branches that were seen to go on, and those that were seen to jump
    pub plan: &'a Plan,
    pub limit: u32,           // ARM instructions at most
}
pub trait Peek {                                                      // guest memory so many bytes from words[0]
    fn read(&mut self, at: i64, to: &mut [u8]) -> bool;               // false: it can't be read
    fn pointer(&mut self, at: i64) -> Option<i64>;                    // where the pointer there leads, from words[0] on too
}
pub fn translate(r: &Request, peek: &mut dyn Peek, out: &mut Unit);   // an unknown word becomes Stub::Undefined

/// What a translation depends on beyond the bytes. A new dependency is a new bit here, never an assumption.
#[repr(transparent)] pub struct Ctx(pub u32);  // el1, fp_trapped, tbi (TCR_EL1.TBI0: data addresses of the low half have a tag), single_step, points (some breakpoint or watchpoint in registers is on for EL0), three of FPCR, wxn (SCTLR_EL1.WXN: which code may run), page size, the guest's feature set number

pub struct Unit {
    pub code: Vec<u8>,
    pub used: Vec<Range<u32>>,        // the words read: what must not change
    pub entries: Vec<EntryPoint>,     // { word: u32, host: u32 }, each entered in the plan with flags Saved
    pub side: Vec<Row>,               // sorted by host offset
    pub maps: Vec<RegisterMap>,       // the register maps that rows name, beside the plan
    pub exits: Vec<Exit>,             // { host: u32, target: i64, stays: bool }: direct branches that leave, a `jmp`, `call` or conditional jump by 4 bytes each, patchable: host is the opcode's last byte, and host + 1 is 4-aligned
    pub relocs: Vec<Reloc>,
    pub is_region: bool,              // of several pages: nobody goes on in its middle
    pub low: Vec<Low>,                // { first: u32, last: u32, register: u8, from_64: bool }: the zeros that a vCPU must have to go on at the rows that begin from first to last
}
pub enum Reloc { GuestPc { at: u32, add: i64 }, Stub { at: u32, id: Stub }, Known { at: u32, id: u32 }, Site { at: u32 } }
```

- **A unit has no address in it but by a relocation.** The same bytes serve every slide, every process and the file.
- **What `peek` gives is a hint.** It is for the tables of a compiler's switches, whose cases then are in one unit, and for the pointers through which one library calls another. Memory may be another one a
  moment later, or in another program that runs the unit, so a unit is right whatever `peek` said: a branch compares the address it computed with those it knows, and looks up any other. What was peeked is no
  part of `used`. False for what would fault, for devices, and where there is no memory behind the words, as ahead of time.
- **A stub between libraries goes straight to where its pointer led.** Behind ADRP, perhaps ADD, and LDR, the unit compares the pointer with the one that was there when the unit was made, and leaves by a branch
  out like any other if it is the same. The unit holds how far the pointer leads from its own place, so it is good where both have moved together.
  macOS puts each program at another place in every start, some 2.3 GiB from its libraries, so there they have not: the file's unit would be wrong, and all of its page would go with it. So over 2 GiB `pointer`
  says how far it is only for code that all programs have (`Host::is_shared`), which is as far from other such code in each start, and else `AWAY`, where no branch goes. The unit then jumps by the lookup.
  Many a pointer leads to a function that puts another in its place at the first call, which is when the unit is made. And often it can't be read then, as its page comes in with this very load. So with another
  pointer, or with any if the unit knows none, the unit asks the runtime (`Moved`). That has it made again with the pointer as it is then: a unit that knew another one at the second time, as it may be the last, and one that knew none at the first, and
  at once: a later start with the translation file would find it there, and drop its whole page for it. The BR's word is in `tagged` from then on, in any
  context, and a unit made with it there never asks: another pointer costs it a lookup, so programs that differ can't have it made in turns.
- **At EL1 the cache remembers where BLR and BR go**, as ring 0 may not go by the CPU's guess: where the host has automatic IBRS, a jump to an address in a register waits for it, some 25 cycles, however often it
  went there before. A comparison and a direct jump do go by the CPU's prediction. So the jump to `Lookup` of such a branch is behind a `jmp` or `call` of its own with an aligned displacement (`Reloc::Site`), with the address in `rax`, `rcx`
  free, and all else as at an exit. The cache may lead that to a comparison with an address and a jump to its code first (section 7). In ring 3 nothing is held back, and a unit of EL0 has no such place.
- **`tagged` is a hint too**: words of the page, in order, that have met addresses with a tag in the top byte. x86 has no page for these, so each such access is done by hand, which takes microseconds.
  In a context with `tbi`, a unit takes the tag out before the accesses at these words, and before any other from the same base register. As most pointers have no tag, the others pay nothing.
  Such a unit is right for an address without a tag as well, so `tagged` is part of no key, and nobody has to know which of the two a unit is. An address of the high half stays as it is, and what is
  written back or noted as an exclusive's address has the tag. In a wide machine `tagged` also has the words of the kernel that have met an address in the last part of its half, which their units can lead elsewhere (section 8).
- **All 80 rounds of SHA-512 on a block are one instruction** where a function has them in a row, some 480 words: `vector/rounds.rs` finds them by following what each half of a register is, a word of the hash or a part of its state, so
  neither a name nor the choice of registers matters. They count as one towards `limit` too. Each constant is loaded once, in order, and no register changes before the last round, so an interrupt has them start again,
  0.2 us at most. A fault that the host mends does the same. For one that the guest is to hear of, or a device's, the first of them goes into `tagged`, and a unit made with a word of theirs there has them one by one:
  then the load that it belongs to faults, with the state before it. Only if the page goes between the host's look (`peek`) and its answer does the guest hear of the fault at the first of them, with the state before that.
- **A unit ends where another of its page begins.** `ends` has all words at which units of the page are entered already, those in the translation file among them, and the unit goes only as far as the first of them on each
  way: code that several ways lead to is translated for one of them. So nothing is walked or translated in vain. That holds in a loop too: whoever began in the middle of
  it has all of it, and is gone on in by whoever comes from outside. Where a page is made again (`runtime::renew`), the first unit that comes to a loop from outside has all of it, or each turn would pay for the border from then on. A unit made earlier
  stays as it is when a later one begins in the middle of it, so both have the words from there to the next entry. `ends` is part of no key: the way on is an exit like any other, so a unit is right whatever `ends` said.
- **Code that never ran stands behind the code that did.** Where `ways` says that a conditional branch was seen to go only one way, what is reached by its other way alone is emitted after the rest, and the branch
  is turned round if its target then comes next. So the CPU fetches what runs without the lines in between. A branch that was never seen, or both ways, changes nothing. `ways` is part of no key, as the unit has the same
  words, and does the same whichever way a branch goes. The ways between the two kinds of code are jumps, with the registers and flags where every jump has them; but where only such a branch leads is no entry for anybody else.
- **A vCPU that comes back to the middle of a unit goes on in that unit**, at a row that says it may be entered (`enter`, below). An interrupt or a fault can stop it at any instruction, and the way back is a jump there that no code
  has. The unit need not be the one that it left, nor the vCPU the same: `Cache::find_back` asks what `find` asks, and gives the last entries before the word, and `Cache::row_near` looks for it behind these, then among all rows of their units,
  both without the lock. A vCPU remembers some of these places with where the registers are there, and the row that an interrupt or a fault has just stopped it at (`Cache::left_at`), and goes there without a walk, as by a lookup table (`Cache::again`). No table or link ever leads to such a place, as the registers are not where units meet.
  Where there is no such row, or a vCPU has come back 16 times from something else than an interrupt, it gets a unit that begins there. Interrupts give it none, however many: a loop would be worse code in that one, and the vCPU stays in it. If the word before goes on to this one (`Translate::goes_on`), that is in the cache like any other, but not in the translation file or at hand: the next interrupt is at another place. And it has
  nothing of what is in front of its first word: a loop around that would be entered in the middle, with its flags saved there in each round, and the vCPU would stay in it. So the way back to the loop's head leads to another unit. That is so behind each floating-point
  exception from the 16th one on, or from the first if the code behind counts on it that there was none. Where a word is in `tagged`, so that nobody goes on behind it any more, the word behind it is not in `ends`.
- **A unit reads words of one 16 KiB page only**, when made at run time. Ahead of time it may span pages; then its key holds all of them.
- **Signing a pointer gives the pointer, and checking one gives it back, always.** Speed is worth more here than the protection. The guest still sees pointer authentication in its identity
  registers, as arm64e code asks for it. PACGA gives a cheap mix of its operands: the same for the same ones, and otherwise different, as those who compare its results expect. The key is left out, as ring 3 has no address for it.
  XPACI and XPACD take away what a CPU does where TCR_EL1.TBI1 is 0, as macOS has it.
  Under QEMU, macOS 26 starts to its desktop and runs Safari with plain signatures; PACGA was Arm's own there.
- **A direct branch out of a unit is linked itself**: the cache writes the displacement of the `call` that a BL is, of the `jcc` that a conditional branch is, or of the `jmp`. The way out is then no jump longer than on an ARM CPU,
  and no line of code is fetched for it. That took 4 to 7 % of the cycles off tcc and python on a Zen 4, and 2 to 3 % off tcc on a Core Ultra 9.
  A `jcc` is one only if nothing is left to do on the way: every register is where the plan has it, NZCV is saved, the pages of programs aren't open to EL1, and no load-exclusive waits for its store. Otherwise it leads to a
  piece behind the unit's main way that does this and ends with a `jmp` of its own, and that is linked. In front of a BL all of it is done in any case. The displacement is aligned to 4 bytes, by prefixes that do nothing.
- **An exit is known by the place of its stub**, which the cache writes behind the unit's code: `call Link` and 12 bytes of data, which are the word it goes to, how far in front of them the displacement is that is to be written, and the
  number of its link, with two bits that say whether a vCPU has come there. Only an exit that is linked has a record elsewhere, of 16 bytes, for the list of those that lead to one unit.
- **A unit changes no guest-visible state it did not get from the ARM code**, and calls nothing but stubs.

```rust
/// One ARM instruction's (or fused group's) host range. Rule 1 of section 9 is written in these.
pub struct Row { pub host: u32, pub word: u32, pub len: u8, pub flags: FlagsAt, pub map: MapId, pub commit: u16, pub enter: bool }
pub fn locate(side: &[Row], host: u32) -> Option<&Row>;
```

**`enter` says that a vCPU may go on at the row's start whatever it did before**, with the registers where the row's map has them and NZCV where `flags` says. Every register is in its place in the vCPU as well then, which the runtime has filled: the code may count on that until it changes the register, as on what it has stored there itself. So the code from there on counts on nothing but the ARM CPU's state:
in between a debugger may have written registers, or a signal's handler have been left. False is always right, and is what a row says unless its emitter knows better. It is false where a later row of the unit counts on something that
an earlier instruction left: a vector register's lanes known to be no NaN, a scratch register that still holds a value, flags that are in EFLAGS as well as in memory, the sum that a switch's index comes from, an ISB
that has done the next one's work. It is false also for whatever is no start of an ARM instruction on the unit's main way, and while the pages of programs are open to EL1.

**`Unit.low` says what a vCPU must have to go on at some of these rows**: zeros in the upper bits of a vector register, from 32 or 64 on. ARM clears them with each scalar result, and x86 takes them from the first source. So a sum that goes round in a loop
needs an instruction that clears them in the very chain that the loop waits for, unless they are known to be zero where the loop begins, which they are if every way there leaves them so. The unit's own code sees to that: nothing is known
where it is entered by a link, a table or a return, nor behind a call, and what comes in there with a full upper half meets the instruction that clears it. A place that the code counts on it from is no entry. But whoever goes on in the middle came none of these ways. So who takes a vCPU there
looks at these registers as they are now, as it looks at NZCV, and if one has something there the vCPU goes on in other code. Whoever only goes back to the row that it was at, with no register changed, needs no look.
What is known where a loop begins is asked at all rows of the unit. Behind an instruction that leaves the zeros itself, as each load of a number does, they are asked from its own row to the last one that counts on them in the same straight run.
The state is ARM's at every row all the same: an exception in the loop shows the upper halves that the instructions gave.

**Stubs**: where translated code asks the runtime. `call` with `rax`, `rcx`, `rdx` as arguments and results; every other register is kept unless the table says otherwise.

| Stub | Meaning |
|---|---|
| `Lookup` | `rax` = ARM address: find or make code, jump there. The host looks into the level's lookup table first, for all units, which changes `rcx`, `rdx`, `xmm0` and the flags; the monitor then into EL0's second one. EL0's BR does the same in its unit, so that each has a jump of its own for the CPU to guess |
| `Walk` | The same behind a gate that was shut (section 7): the runtime does not ask the lookup table, which led there or has nothing better. No unit names it. In the monitor a shut gate comes here by code that asks the table first (`way::shut`), and goes on by itself if the entry's gate is open |
| `Link` | A direct branch not yet linked: the address behind the call is its `ExitId` |
| `Site` | The branch at a `Reloc::Site`, which goes to the ARM address in `rax`: as `Lookup`, but the cache may remember the address there. The address behind the call is its `SiteId`. No unit names it |
| `Svc`, `Hvc`, `Brk`, `Undefined`, `Eret` | Exceptions, with exact state. At `Svc` and `Eret` all registers are where the plan has them and NZCV is saved, and at `Svc` `rax` is the ARM address behind it and `edx` its immediate: enough to go on in another unit without a look at this one |
| `Hvc` in EL1 | Only for what the unit does not answer itself: `hvc #0` with one of `el1::psci::OFTEN` in W0, by which macOS sets keys at each switch between programs, is X0 = 0 and nothing else, as nothing here has a key |
| `FloatTrapped` | The same, for every instruction with a V register and MRS and MSR of FPCR and FPSR, in a unit whose `Ctx` has `fp_trapped`: CPACR_EL1.FPEN |
| `SysRead`, `SysWrite` | A system register that is more than a word of `Vcpu`; also FPSR, a write of FPCR, and `MSR` of an immediate |
| `Quick` | `ICC_IAR0`, `ICC_IAR1`, `ICC_EOIR0`, `ICC_EOIR1` and `ICC_SGI1R`, which each interrupt of a kernel takes several of. `ecx` has the register's number, bits 20 to 5 of the word. The host may do it and return, with the value in `rax` and every register but the scratch ones kept; then `Private.pending` has `el1::LOOK` if an interrupt waits behind it, and an SGI is as much behind the vCPU's earlier stores as by the long way. If not, it has changed nothing, and the runtime takes it for `SysRead` or `SysWrite`. Also a write of `CNTV_TVAL` that the unit does not do itself. Also a `TLBI` by address for all vCPUs (`el1::is_quick_tlbi`), whose bits are the operation and `unit::QUICK_SYS`: the host may do it there if no code is at its addresses (`Cache::has_none_at`), as the unit goes on right behind it. If it has done it only in part, or an interrupt came meanwhile, the runtime takes it for `Tlbi` and has all of it done again, which changes nothing more |
| `Tlbi`, `Ic`, `Dc`, `At` | Maintenance |
| `DsbIsh` | Where queued maintenance must be finished: if `Shown.unfinished` says so; `DMB` is emitted inline, and `ISB` is nothing (rule 7) |
| `Wfi`, `Wfe`, `Sev`, `Yield` | Waiting |
| `Moved` | `rax` = ARM address that a branch goes to, by a pointer that led elsewhere when the unit was made, with `rdx` = 0. Or that couldn't be read then: `rdx` = one more than the word that the unit is to be made from again, now |
| `Tables` | Nothing but that the host follows the page tables, as it does whenever a unit has been left (section 8). The instruction that found `Private.switched` set begins again behind it |
| `Op(n)` | A rare operation done in Rust: `fn(&mut Cpu, word: u32)`, no memory access. `n` is below 1024; `Op(0)` is all that the instruction does |
| `Mem(n)` | A rare memory form: does its accesses through `Memory::read`/`write`. `n` is below 1024; `Mem(0)` is all that the instruction does |

### What a unit may rely on

A unit runs again and again, in later starts and other programs, after everything that it was made by may have changed. **So whatever its code relies on is compared, by the cache or by the code itself.** Whoever adds a
read to the translator adds it here, with what compares it. There are three kinds:

- **Its own words**: in `Unit.used`, which the cache compares. A word that was only looked at belongs there too, if the code would be wrong with another one.
- **What the code tests each time that it gets there**, with a way out for any other answer.
- **What only gives the unit its form**: how far it goes, what stands next to what. The code is right whatever the answer was, so nothing compares it. A test shows that, by changing what was read: `tables` in `crates/bare` does for the first three below.

| what is looked at beside `Unit.used` | what for | what compares it |
|---|---|---|
| the word behind a call | whether the unit goes on there | nothing: form only. A return goes where its address says |
| a switch's words before the branch, its table, and the word before each case | which cases are in the unit | the branch tests the address that it computed, and looks up one that it doesn't know. The cases' own words are in `used` |
| the pointer of a stub between libraries | the way out behind it | the code compares the pointer that it loaded |
| `tagged`, `ends`, `splits`, `ways` | where a tag is taken off, where the unit ends, what stands aside | nothing: form only |
| whether a load of SHA-512's rounds could fault | the rounds as one instruction | the load itself, which faults if it can't be done |
| `Ctx`, the page size, what the CPU can do | the code | they are part of the key, and of the number that the translation file is for |
| *regions only:* the words behind it that write the flags | flags that are not made | they are in `used` |
| *regions only:* the path that was seen | which way is followed | each branch on it is done, and leaves the region if it goes another way |
| *regions only:* where a branch to a register, or a return, led | the way on | the code compares the address, unless the region itself did the call |
| *regions only:* that memory still has a value that the region loaded or stored, how an address is aligned, whether a pointer is signed | what is left out behind it | the code tests it, and again each turn of a loop |
| *regions only:* its other pages, their distance, and that they may be executed | code of several pages in one | the marks at its gate (section 7) |

What a register holds is never known when a unit is made: it begins with none. Whether data may be read or written is up to the MMU, at each access.

## 6. What a host gives (`Host`)

The monitor, `run-user` and `run-vm`'s test monitor each implement this, so the loop around units is written once, in `runtime`. It keeps the ARM registers in `Vcpu` whenever it asks the host
something, with `pc` at the instruction in question.

```rust
pub enum Next { Resume, Goto(u64), Leave }   // Resume: after the instruction, or for a fault the same again; Goto: at this ARM address, in the new context
pub enum AfterFault { Next(Next), ByHand }   // ByHand: the runtime has the instruction done through `read` and `write`, and goes on behind it
/// The CPU's registers, raw, as a host's assembly saves and loads them. What they mean is the runtime's to say.
#[repr(C, align(64))] pub struct Frame { pub v: [[u64; 2]; 32], pub gpr: [u64; 16], pub rip: u64, pub eflags: u64, pub mxcsr: u64 }
pub enum Left { Stub(Stub), Back, Fault(Option<Access>), Float, Interrupted }                // why translated code stopped; None: the CPU told no address
pub struct Access { pub va: u64, pub write: bool }                                      // the first address that failed
/// All that an instruction done by hand needs: `xlate::access` takes it, on an arm64 host too.
pub trait Memory {
    fn read(&mut self, vcpu: &Vcpu, va: u64, to: &mut [u8]) -> Result<(), u64>;         // the error: the first address that failed; then nothing was read
    fn write(&mut self, vcpu: &Vcpu, va: u64, from: &[u8]) -> Result<(), u64>;
    /// One step against other vCPUs: stores the lowest `bytes` of `new` if memory holds those of `old`; what memory held.
    fn exchange(&mut self, vcpu: &Vcpu, va: u64, bytes: usize, old: u128, new: u128) -> Result<u128, Undone>;
}
pub trait Host: Memory {
    unsafe fn enter(&mut self, vcpu: &mut Vcpu, frame: &mut Frame) -> Left;             // loads the frame, runs, saves it again
    fn empty_returns(&self, el1: bool) -> u64;                                          // rsp at the sentinel pair of that level's stack
    fn space(&mut self, vcpu: &Vcpu) -> SpaceId;                                        // whose code the vCPU has found; in EL1 the last one said will do
    /// Walks with execute permission for the current context.
    fn code_page(&mut self, vcpu: &Vcpu, va: u64) -> Result<CodePage, Fault>;
    /// Which of some pages this vCPU's tables lead to now, and let it run: the one that `code_page` has just found, and others of its run (section 7).
    /// Asked while the cache may hold any of its locks, so it takes none that anybody holds who calls the cache, and only where pages have marks. Without them it is left as it is.
    fn look(&mut self, pages: &mut [Asked]);
    /// Copies the words of the page that `code_page` has just found with volatile reads, by its frame: other vCPUs may be writing it, and all that is
    /// made of it, or compared with it, comes from the one copy. Asked only when the cache has no unit there: in a start of Linux, after a third of the walks.
    fn copy_code(&mut self, vcpu: &Vcpu, page: &CodePage, to: &mut [u32; 4096]) -> Result<(), Fault>;
    /// The word at `pc`, if a fetch would find it in the page at `frame` now: for a load or store that its unit has left, as units don't keep their words.
    /// `None`: it would not, or the host doesn't say. Then the page is copied and compared with the unit.
    fn word(&mut self, vcpu: &Vcpu, frame: u64) -> Option<u32>;
    fn peek(&mut self, vcpu: &Vcpu, va: u64, to: &mut [u8]) -> bool;                    // RAM as the context may read it, for `Peek`; never a device, never a fault
    fn is_shared(&mut self, vcpu: &Vcpu, va: u64) -> bool;                              // whether all programs have the code there: its mapping is global
    fn target(&self, vcpu: &Vcpu, pc: u64) -> u64;                                      // the PC after a jump to `pc`: without a tag
    fn exception(&mut self, vcpu: &mut Vcpu, e: Exception) -> Next;                     // svc, hvc, brk, undefined, eret, no code at pc, unaligned access, the end of a step, a breakpoint
    fn to_step(&mut self, vcpu: &mut Vcpu) -> Option<bool>;                             // PSTATE.SS of a vCPU whose context has `single_step`. None: steps are off where it is now, and the bit is gone
    fn has_stepped(&mut self, vcpu: &mut Vcpu);                                         // clears it
    fn breakpoints(&mut self, vcpu: &Vcpu) -> [Option<u64>; 6];                         // of a vCPU whose context has `points`, each time that it comes from the host. The host sees to its watchpoints as well
    fn data_fault(&mut self, vcpu: &mut Vcpu, word: u32, va: u64, write: bool) -> AfterFault;   // of the instruction `word`, at `pc`
    fn sys_read(&mut self, vcpu: &mut Vcpu, r: SysReg) -> Option<u64>;                  // None: undefined
    fn sys_write(&mut self, vcpu: &mut Vcpu, r: SysReg, v: u64) -> Option<Next>;
    fn maintain(&mut self, vcpu: &mut Vcpu, word: u32, v: u64) -> Next;                 // tlbi, ic, dc, at
    fn synchronize(&mut self, vcpu: &mut Vcpu, word: u32) -> Next;                      // dsb, isb
    fn wait(&mut self, vcpu: &mut Vcpu, word: u32) -> Next;                             // wfi, wfe, sev, yield
    fn interrupted(&mut self, vcpu: &mut Vcpu) -> Next;
    fn breathe(&mut self, vcpu: &mut Vcpu) -> Option<Next>;                             // between two parts of something long that the runtime does: what `interrupted` would say if something has come, else None, and it goes on
    fn is_called(&mut self) -> bool;                                                    // in the middle of such a part: whether `breathe` would say something. If so the part ends there, `breathe` is asked, and the vCPU comes again. No lock is held
    fn call_others(&mut self);                                                          // every other vCPU leaves translated code; does not wait for it
}
pub enum Undone { Fault(Access), Unaligned(Access), Unknown }                           // why an instruction was not done by hand
pub struct CodePage { pub words: usize, pub frame: u64 }                                // words: 4096, or 1024 for a 4 KiB page
```

- **While the host is asked, the vCPU is out of translated code** and holds nothing of the cache, but in `data_fault`, `Exception::Unaligned`, `sys_read`, `sys_write`, `read`, `write` and
  `exchange`, which can go on where they were in the unit. In those it must not call `Cache::quiet` and then say `Resume` or `ByHand`.
- **`code_page` is asked only for code that translated code would not find either.** After a stub, a fault or an interrupt the runtime calls `quiet` if anything was dropped, then looks in the vCPU's
  current lookup table, and enters what is there. So a host that changes what an address means, or may be run, says so (`Cache::unmark` for some addresses, `Cache::forget` for whole spaces or one vCPU) or gives another `space`; the
  walk of the next `code_page` alone does not make it so.
- **Nobody waits for a vCPU that was not asked.** When the cache is full, the pages that came first are dropped (`Cache::make_room`), and their memory is free once every vCPU has been `quiet`. One that loops inside a unit never
  is by itself, so the runtime calls `call_others` first. An interrupt that arrives as `Left::Interrupted` is enough: the runtime of the other then calls `quiet` before it goes on. The host remembers
  one that comes while the vCPU is outside translated code, and lets the next `enter` end with it at once. Whoever waits for memory calls its own `quiet` again and again
  meanwhile, so that waits don't add up, or go in a circle. A vCPU that sleeps in the host is `away`.
- **`enter` may do `Svc` and `Eret` by itself** and stay in translated code, as `exception` and the runtime would: at both stubs every register is where the plan has it, and NZCV is saved. Code of the
  other level may be entered if `Private::ready` has its `Ctx` as it is now, with the fields for floating point, and `returns` is not 0: then the level's lookup table is current and nothing in it or on that return
  stack was dropped before the vCPU was last let go. The host keeps the `rsp` of the level it leaves in that one's `returns`. Where there is no code yet, `enter` ends at the new level with
  `Left::Stub(Lookup)`, or after an `Eret` with `Left::Back`, which the runtime takes for a way back to the middle of a unit (section 5); the ARM address in `rax`, and that level's `rsp`, or 0 if it is not ready. An interrupt that comes meanwhile must still end `enter` before a unit runs on.
- **The same holds for an access that faults.** `Homes::take` brings the ARM CPU's registers home from the row where the CPU stopped, `data_fault` answers as it does the runtime, and then the vCPU goes on: in the unit, where the
  runtime would, for `Next::Resume`; or at the address of `Next::Goto`, with the registers of `runtime::give`. The vector registers stay in the CPU, so a row that has them elsewhere than the plan is the runtime's. So is every other answer:
  then `enter` ends with the `Left::Fault` that it is, and the runtime begins anew, as nothing has been done.
  **First the host maps the page if the level may use it like that**, without asking which instruction it was, and the vCPU goes on at that same host instruction, whatever its row: as at a miss of the TLB, nothing that translated
  code can see has changed. `LDTR` counts as EL1's own there; where units do it, no page of the low half is mapped that EL0 may not touch (section 8).
- **An interrupt that comes in translated code need not end `enter`** if nobody has asked for the vCPU: no `dsb`, no cache that waits for memory (`call_others`), no VMM. The host does what `interrupted` does, and then the vCPU goes on at the
  vector, or at the start of the row, **never at the host instruction where it was**: that one may be about to go by something that was read before and is otherwise now, as whether an interrupt waits. For that the CPU must have stopped before the
  `commit` of a row, and at its first byte unless it says `enter`; to go to the vector, one that has the vector registers where the plan has them, as for a fault. Anything else ends with `Left::Interrupted`.
  What the row had loaded until then is loaded once more, as after any fault or interrupt (section 9, rule 2). A row that has stored to memory is behind its `commit`, so no store is done twice.
  Loading twice is right for memory, and nothing else can have been: a device's page is in no table of the CPU's, so an access to it has faulted.
  Attending it changes nothing that a unit has asked in an earlier row and still goes by, which is PAN, the context and `low_end`: where an address lies is asked once for all accesses by a base (a build with `checks` ends there if it did).
- **An `Eret` back to where a fault or an interrupt stopped the vCPU** goes on at the start of that row, with all general registers and the flags as the ARM CPU has them then (`Homes::give`) and the vector registers as they are in the CPU, which
  is where the plan has them at an `Eret` too. For that the address and the context are the same, the flags some that the row can have (`Homes::have_flags`), and `Cache::again` allows it: it asks what a gate and a lookup table ask, so
  after a drop, a `TLBI` or a switch to other tables the vCPU goes the long way.
  Only the last step is another one than of any `Eret`. Until then all is done that an `ERET` does: the exclusive monitor is open, so a `STXR` there fails; an interrupt that the new masks let in is taken instead; PAN is as SPSR has it. SPSR.IL,
  or a mode that there is no way to, ends `enter`. SPSR.SS does nothing by any way, as nothing here steps. The level is `ready`, with its return stack, or `enter` ends with `Left::Back` as above.
  What else the kernel may have changed without a drop is in the context, so the addresses do not fit then: CPACR_EL1.FPEN, and of FPCR all but what MXCSR has, which follows each write of FPCR and FPSR.
  Interrupts are off from the question to the way in. One that asks for the vCPU in between stops it at the first instruction there, as behind a gate.
- **FPCR and FPSR are the units' and the runtime's**, as `Cpu` and MXCSR hold them: a host is not asked. xlate's units read both and write FPSR; a write that changes FPCR is the runtime's. FPCR.FZ, FPCR.DN and "FZ16 or AHP" are bits of `Ctx`, which the runtime adds to `Private::ctx`; the
  rounding is in MXCSR alone. After a write that changes one of them the vCPU goes on in another unit, with an empty return stack.
- **Accesses by hand.** Some must not be done by the unit: those to a device, and those of EL1 to a page of the low half with AP[1] = 0 once units do `LDTR` there (section 8). Neither is in the CPU's tables then, so both
  arrive as `data_fault`, and the host answers `ByHand`. The runtime then has `Translate::access(0, ...)` do the whole ARM instruction of that row, and goes on at the next row, with the flags
  where that one expects them. **Each element is one call of `read` or `write`**, of 1, 2, 4 or 8 bytes, in the architecture's order: a 4-byte LDR is one read of 4 bytes. An LDP or STP of
  two W registers inside 16 aligned bytes is one call of `read_words` or `write_words`: one step in memory, as FEAT_LSE2 has it, and for a device two accesses of 4 bytes, which only the host can tell apart. Elsewhere it is two calls. 16 bytes at a multiple of 16, of LDP, STP and Q registers, are one call, which a device sees as two of 8; at other addresses they are two calls. In memory, a call whose bytes lie inside
  16 aligned ones is one step for the other vCPUs (rule 9). A prefetch is none.
  If a call fails, no register has changed, and `data_fault` is asked again, with the first address that failed and `pc` still at the instruction. `Resume` and `ByHand` then mean the same:
  all of it once more, by hand. What it had accessed until then stays accessed, as ARM allows: an access that lies half on a device's page and fails on the other half may reach the device twice.
  An instruction that nobody can do by hand is `Exception::Undefined`, and one that ARM wants aligned is `Exception::Unaligned`; both before any access.
  Every load and store that has code in units can be done by hand, and so can LDTR and STTR at EL1, for which a unit calls `Mem(0)`. So **`read`, `write` and `exchange` have the rights of the
  instruction at `pc`**, as `data_fault` has: LDTR and STTR go as EL0.
  **What this asks of a unit**: an instruction that accesses guest memory is not in code that lies apart from its row, and is the first of its row, if that is a group.
- **Atomics by hand** are `exchange` alone: CAS and STXR one call, the others one after the other until the value they were computed from is there. `bytes` is 1, 2, 4, 8 or 16. For 16, `va` is a
  multiple of 16; for fewer, all of them lie inside 16 aligned ones: for any other address the caller has said `Unaligned` before. It needs the right to write, also where memory holds
  something else than `old`, so that a compare that fails faults like a store. Where there is no such step, as on a device, it is `Unknown`, which nothing was done for.
- **`sys_write` may change what the unit was made for.** If the vCPU's `Ctx` or space is another one after `Resume`, it goes on at the next instruction through a lookup. A host after whose write EL1 may find other code at the same addresses answers
  `Goto` to the next instruction, which leaves the unit as well. Otherwise the vCPU stays in it, with the ARM registers that `Vcpu` then has, as SP may be another one. `MSR` of an immediate comes with a `SysReg` of the word's bits 20 to 5, so with the immediate in CRm, and no value.
- **What EL1's units do themselves**: the registers that are a word (`el1::plain`, which also has the bits whose change is the host's), CurrentEL, SP_EL0, SPSel, DAIF, DIT, PAN, SSBS, and UAO but to set it; and CNTV_CTL_EL0 to read it, where its ISTATUS is known (the timer is off, or its line is high already), and CNTV_TVAL_EL0 to write it,
  where the new deadline isn't before the count from which `el1::timer::allow` lets them: the CPU's timer comes by then in any case, and the host then goes by the registers. Units of EL0 have DIT in `Cpu.dit`. A DC by address,
  other than ZVA, reads a byte there: nothing is to be done about the line, but the address may fault, for which the host finds the DC at `pc`. A write of DAIF that leaves I or F clear asks the
  host if `Private.pending` has `el1::LOOK`, and is the unit's own otherwise. So a host sets that bit before the vCPU goes on in translated code, whenever an interrupt may be waiting, masked or not.
- **The runtime needs no operands of stubs.** It takes the ARM word from the unit: those of `Svc` are for a host that does it by itself, and `SysRead` and `SysWrite` have only the value, in `rax`.
- **A stub other than `Lookup` and `Link` gets the address behind a call that is inside its instruction's row**, before that instruction has changed any ARM register. But for
  `Tables` and `Quick`, which may return (`Stub::is_called`), the stub is not called itself, as the CPU would guess all later returns wrong: the unit calls what is right behind, which the CPU doesn't take for a call, and jumps to the stub. For `SysRead`, `SysWrite`, `Op` and `Mem` the runtime has it
  go on behind that jump, 5 bytes on (`Stub::behind`), and the jump counts as their first change (rule 2); `Op` and `Mem` leave their results in the ARM registers, in the row's map, and flags in `Cpu.flags`. After all others the vCPU goes on through a lookup, at the next instruction, or behind `Moved` where the branch goes.
- **The host sets `rbp`** in `enter`, as the vCPU has one address for each ring (rule 11). The runtime leaves it alone.
- An interrupt inside an instruction that must not be started again (rule 2) is taken after it: the runtime sets the trap flag in `Frame.eflags` and enters again.
- **The trap flag is good for one entry**, and clear in every frame that comes back. The entry ends as `Interrupted` after one host instruction, or as `Fault` or `Stub` if that instruction
  faults or goes to a stub. The stub's own code is never stepped: a host whose trap arrives there clears the flag and lets it finish.
- **A fault without an address.** x86 tells none (#GP) for an address that is not canonical, and for one that is not aligned for `cmpxchg16b` or `vmovdqa`. ARM needs it for FAR_EL1, so the
  runtime asks the translator what the ARM word accesses with the registers from before it (`Translate::reach`). If part of that is not canonical, it is a `data_fault` at the first such address;
  if not, it is `Exception::Unaligned`. So a unit uses an instruction that needs alignment only where ARM does too, or behind a test.
- **An address with a tag** (TCR_EL1.TBI0) is such a one. `data_fault` gets it as it is, tag and all, as FAR_EL1 does. If the page is there the host says `Resume`, and the runtime has the instruction
  done by hand, so `read`, `write` and `exchange` take tags too. The second time at the same word the unit is dropped (`Cache::met`), and the next one takes the tag out;
  the translation file is told that its units of that word are outdated (`Kept::outdate`), and gets the new ones. An access of that one that
  fails is a `data_fault` at the address with its tag. The high half has no tags in macOS (TBI1 is 0); where it has, each access is done by hand.
- **A fault with an address is ARM's, not x86's**: the runtime asks `reach` there too. An atomic faults as a write even where x86 only reads first, and an address below the one ARM has
  (DC ZVA with an address inside its block) becomes that one, and one whose tag the unit took out has it again. What is left to the host is ESR's WnR for an atomic: 0 if the page does not let it read either, else 1. Unaligned atomics arrive with
  `write` false, as ARM has it.
- **Exclusives.** LDXR notes its address and what it read in `Cpu.excl_addr` and `excl_val`; STXR is a compare-and-exchange with that value, and then closes the monitor (`excl_addr` = `u64::MAX`), as
  CLREX does. So no store of another vCPU needs to know of a monitor. If others change the value and change it back in between, that STXR succeeds, where ARM's would fail. Nobody can tell where the vCPU accessed nothing
  else in between: it is as if LDXR came right before STXR, behind all that the others did. Where something was loaded in between it can be a wrong answer: whoever takes the first node off a list loads the node's `next` between the two, and that is out
  of date once others have taken two nodes and put the first one back.
  - **A pair is *strict* if something is left of a load by way of the value**: a load whose address hangs on what LDXR has read, as the `next` of a list's first node does, or a ring's entry whose number LDXR has read. An address
    hangs on it by way of registers, flags, and memory that the pair itself has stored to. Something is left if a register or a flag hangs on such a load as the store comes, whether anybody reads it or not, if it was stored or is the
    address of a store, or if a branch on it had two ways that both lead to a store-exclusive. A pair is strict too if an atomic or a call comes between, and wherever the translator can't follow.
  - **All others go by the value**: those that load at any other address, whatever they do with it, and those that store in between. Compilers make them of a loop that updates a word: for a CPU with LSE they make a load, the
    same work and a compare-and-exchange of the same source, and that goes by the value on every CPU. So do those with a load by way of the value that only decides whether to go on to the store: programs count an object's users so, and
    look at a flag of its class in between. That flag can be out of date then, and so the guard may choose wrongly whether this store is done: "take the last one if there is no next" may take it though there is a next by now.
    [plan.md](plan.md) has both among the differences from an ARM CPU. A way out of the unit counts as one that leads to no store-exclusive, though one may be behind it: that one is strict, and the one in the unit goes by the
    value. To count it otherwise would make a pair strict or not by where units happen to end.

  For strict pairs, and only for them:
  - **A unit notes that something came between.** At the latest before the STXR it stores a byte into `excl_addr` that makes it no address (`Cpu::BETWEEN`), and so it does before a call or a return and on every other way out
    with a pair open: no unit knows what another one does, so a pair in two units counts as one with something between. The runtime does the same where it lets a vCPU into a unit with the monitor closed, as after an interrupt that the guest
    doesn't see. LDXR writes the address anew. A unit doesn't end inside a pair because another begins there. A page's end can't be helped.
  - **Its STXR is done by hand**, by the way that it takes for another address as well, so the others have the code that they would have without this. It fails unless `Memory::is_kept_alone`: that no other vCPU has stored anything since this vCPU
    was last told that it isn't, which was before this LDXR. Being asked is what has the host keep the others out. So the first try always fails, as ARM lets it, and the program's next one mostly stores.
  - **The monitor keeps the others out** of ARM code and of what is stored by hand (its module `alone`), one vCPU at a time for all addresses. It waits for none that is at a device, as that may take seconds to answer: such an access stores nothing in the ARM system's memory by itself, and whatever the vCPU does behind it begins with a look whether it is to stay out. Whoever waits ends that 100 us after it began, or as soon as the host has put that vCPU off its CPU, as the program may never try again, and half of
    that is what the others have to come out. **Where they come out later, the next one has twice the time for that**, up to 6.4 ms: a host that is a virtual machine itself may take longer than 50 us for every interrupt to a vCPU,
    and then no try would ever be long enough. What was enough stays, for the whole machine, and is halved once a quarter of it would do. The time for which the vCPU that waits had no CPU itself doesn't count. A monitor that takes a machine over begins with 50 us again.
    Where nothing came of it, it has cost some of what all programs have together, by its length: three of the short ones in a row at most, and then one in 4 ms. So the others lose no more than a
    twentieth of any 10 ms to tries that come to nothing. A vCPU that never comes out costs them 25 ms in the first second and 1.3 % behind that. While there is nothing left, such an STXR only fails. A try that gets done costs nothing. So two such vCPUs don't stop each other, and each program gets through in the end, but for one
    whose try takes longer than some 50 us or has an exception in it each time: ERET opens the monitor on ARM's CPUs too, and ARM promises progress only to pairs without another access. A host without other vCPUs says true at once. So does one
    that can't keep others out, and there such an STXR still succeeds if the value came back.
  - **An arm64 host has none of this**: the guest's pairs run as they are, and the CPU's own monitor sees every store. But for a pair at an address that is no multiple of its size, which is done by hand: there the value alone decides.

  What a host does for it:
  - **ERET sets `excl_addr` to `u64::MAX`**, as ARM's clears the monitor. Without it a thread that comes back between its LDXR and its STXR could succeed by the value that another thread read.
    Taking an exception or an interrupt changes nothing, and neither does an interrupt that the guest does not see.
  - **WFE returns soon by itself.** ARM wakes it when another CPU writes to the address of the last LDXR, and kernels wait for a lock that way. Here nothing tells:
    the monitor compares what is at `excl_addr` with `excl_val` until it differs, a vCPU does SEV or a microsecond is over. Then it lets another vCPU run that has no CPU.
- **Floating-point exceptions (#XM) are how x86 says that ARM's answer is another one.** MXCSR leaves unmasked what leads there: an invalid operation, as the NaN it makes differs in sign and the
  one it takes over may be the other operand's; and with FPCR.FZ set also denormal operands, underflow and a division by zero, as x86's own modes for denormal numbers tell of them otherwise. The CPU does
  not do such an instruction, and the host says `Left::Float` with `rip` at it. The runtime then has `Translate::operate(0, ...)` do the ARM instruction of that row, forgets MXCSR's flags for
  what is not masked, and goes on at the next row, with the flags where that one expects them. So ordinary numbers cost no check, and EFLAGS stay.
  Once FPSR has told of a denormal operand and of an inexact result (IDC and IXC), there is nothing more to tell until a program clears those bits, and x86's mode for operands (DAZ) is on; the same
  with an underflow and an inexact result (UFC and IXC) and the mode for results (FTZ). Either takes IXC, as x86 notes that before it traps for an underflow. So MXCSR goes by FPCR and FPSR: the runtime makes it anew whenever it loads the registers, also behind its own write of FPSR, and
  a unit's `MSR FPSR` goes to the runtime if a mode is on. x86 rounds before it looks whether a result is denormal, in its mode too, so with FZ units test for the least normal number either way.
  **What this asks of a host**: CR4.OSXMMEXCPT set, or `SIGFPE` taken; nothing else, as the frame has `mxcsr`. Ring 0 code raises #XM as well as ring 3's.
  **What it asks of a unit**: an instruction that may raise one is not in code that lies apart from its row, and comes before any change of an ARM register. Nor is it behind the first
  instruction that overwrites EFLAGS, if NZCV is there alone and somebody still needs it. Debug builds look at this in every instruction that they translate.
  `Runtime::float_traps` counts them, each a few hundred nanoseconds. One kind is common enough to be tested for instead: a number that no integer of the size is near enough to, which
  JavaScript engines convert, or round by FRINT32Z, to see if it is an integer. The translator does that off the main way. Not for vectors: a start of macOS has fewer
  than a hundred thousand of both, and the test costs half as much again as the conversion. What is invalid in FADD, FSUB, FMUL, FDIV, FABD, FNMUL, FRECPS and FRSQRTS,
  FSQRT of a number below zero, which a compiler makes of `sqrt(d > 0 ? d : 0)`, and a NaN in FCMPE, FMAX, FMIN, FMADD, FMLA and their kind are common in few places: where one has raised an exception 100 times (`Translate::learns`), its word goes into `tagged`, and a unit made from then on does it without.
  Each address has a count of its own, so any number of such places by turns learn, and those of the same page that are half as far do so along with it. After 200, 400 and so on its unit is made again once more, as one from before may have the place too.
- The first form leaves translated code for each stub, saving every register. Shorter ways for the frequent ones come once they are measured.

## 7. Code cache (`cache`)

```rust
pub struct Key { pub frame: u64, pub va_page: u64, pub ctx: Ctx }        // no space: all programs that have the frame there have the same units
pub const fn frame(at: u64, words: usize) -> u64;       // `Key::frame`: which page of ARM memory, and of which size. All that takes a frame takes this
/// A unit as bytes, as the cache and the file have it, checked.
impl Image {
    pub fn new(u: &Unit, words: &[u32]) -> Result<Image, Malformed>;         // `words` are its page's
    pub fn is_of(&self, words: &[u32]) -> bool;                              // whether it was made from these
}
pub struct Asked { pub key: Key, pub found: Option<Mapping> }             // by which mapping a vCPU's own tables lead to a page, if they do
pub struct Mapping { pub global: bool, pub bits: u32 }                    // its size is 1 << bits bytes
impl Cache {
    pub fn now(&self) -> Moment;                                             // taken before the walk and the copy of the page (rule 6)
    pub fn marking(self, sets: Box<[&'static MarkSet]>) -> Cache;            // each vCPU finds pages by itself: these are the marks of each. For all of the monitor's; `run-user` has one program and no marks
    /// The unit and the host address, which this vCPU may enter from now on. `None` if there is no unit, `look` does not find the page, or its bytes may have changed after `since` or wait for `compare`.
    pub fn find(&self, cpu: usize, k: &Key, word: u32, since: Moment, look: impl FnMut(&mut [Asked])) -> Option<Found>;
    /// The same for a vCPU that no code sent there: where no unit begins, the last entries before it, and the row behind one of them to go on with. That is good as long as a unit that was found.
    pub fn find_back(&self, cpu: usize, k: &Key, word: u32, since: Moment, look: impl FnMut(&mut [Asked])) -> Option<WayBack>;   // Entry(Found) or Near(Near)
    pub unsafe fn row_near(&self, near: &Near, word: u32) -> Option<(Middle, Origin)>;   // no lock
    pub unsafe fn left_at(&self, origin: &Origin) -> Option<Middle>;   // the same for the row that the vCPU has just left; no lock
    pub unsafe fn again(&self, cpu: usize, place: &Middle) -> bool;   // whether it may go there without a walk: that very unit still stands and the vCPU has its page's mark; no lock
    /// `compare` and `tagged` take the lock only for a frame that may have been dropped or met a tag, and `digest` only for a page without units.
    pub fn compare(&self, frame: u64, since: Moment, words: &[u32]) -> bool; // false: there was no reason to. After an `ic`, with a copy taken since then: `find` finds again what was made from the same words
    pub fn place(&self, k: Key, walk: impl Into<Walk>, digest: Option<PageDigest>, u: &Image, at: &dyn Addresses) -> Result<(UnitId, u64), PlaceError>;   // the unit, and the address of its first byte. `Err(Later)`: much waits to be freed, and a part of it is; the vCPU takes its interrupts and then asks again
    /// A unit with words of several pages, which is entered in the first ([below](#regions)). `since` is from before the first word of any of them was read. `Err(Alone)`: one of them sleeps, or no other unit begins there.
    pub fn place_region(&self, pages: &[Key], since: Moment, u: &Image, at: &dyn Addresses) -> Result<UnitId, PlaceError>;
    /// The rest of a page's units that the translation file has, some at a time, once the first of them that is asked for is there: `is_new` says beforehand that the page has none.
    /// They take no room that others will need, and `link_page` links them to one another. `place_more` is false if the page changed, went or fell asleep since: it gets no more then.
    pub fn is_new(&self, k: &Key) -> bool;
    pub fn place_more(&self, k: Key, since: Moment, units: &[Image], at: &dyn Addresses) -> bool;
    pub fn link_page(&self, k: &Key);
    /// Which ways the page's conditional branches take, asked for while they run. From `stop_at_ways` on an `int3` stands in the units that are there where each way begins that isn't known, and the first vCPU
    /// that comes to one takes it out by `pass` and goes on: false if the `int3` was no such. `ways` adds those that were taken since, true if any is new, and `go_by` takes the other `int3`s out.
    /// All but `pass` take the lock for one unit or some at a time, and call `breathe` between.
    pub fn stop_at_ways(&self, k: &Key, words: &[u32], known: [&Words; 2], breathe: &mut impl FnMut()) -> bool; // false: nothing is left to ask
    pub unsafe fn pass(&self, host: u64) -> bool;
    pub fn ways(&self, k: &Key, words: &[u32], to: &mut Notes, breathe: &mut impl FnMut()) -> bool;
    pub fn go_by(&self, k: &Key, breathe: &mut impl FnMut());
    /// For ways through code: whether a unit begins at a word, whether a region does, and which words are linked to which ones of other units (`Lead`). The page and the word of the
    /// call that a pair of a return stack is from, and where the vCPU that is at a host address came into the unit there. `None`: there is no such unit any more.
    pub fn is_start(&self, k: &Key, word: u32) -> bool;
    pub fn has_region(&self, k: &Key, word: u32) -> bool;
    pub fn leads(&self, k: &Key, breathe: &mut impl FnMut()) -> Vec<Lead>;
    pub fn call(&self, pair: [u64; 2]) -> Option<(Key, u16)>;
    pub fn entered(&self, host: u64) -> Option<(Key, u16)>;
    pub fn next_page(&self, after: Option<&Key>) -> Option<Key>;             // for whoever goes over all pages with units, one at a time
    pub fn next_in_turn(&self, turn: &mut Round, number: u64) -> Option<Key>; // the same for whoever seldom has the time for all of them: each turn begins at another page
    pub fn link(&self, exit: ExitId, to: Found) -> bool;                     // checked under the lock: false if either is gone, or rule 4 forbids it
    /// Where an exit goes, and the code there if this vCPU may enter its page: linked, without a walk. And the same for an address that was not in its table, entered there.
    /// They find it without the lock, and only link or enter it if they can have the lock at once, or once some have come there without. `link` and `enter` as well.
    pub unsafe fn follow(&self, cpu: usize, exit: ExitId) -> Option<(u64, Option<Found>)>;
    pub unsafe fn follow_in(&self, cpu: usize, t: Table, pc: u64) -> Option<Found>;
    pub fn guess(&self, site: SiteId, pc: u64, addrs: &dyn Addresses) -> Option<ExitId>;   // the exit for this address that a branch in a register has remembered, or remembers from now on: to `follow` or link. `None`: look it up
    pub fn table(&self, ctx: Ctx) -> Option<Table>;                          // address and mask for `lookup`: one table for a context, for all vCPUs and programs, made when first asked for. Every drop clears it
    /// The row at a host address, and all of the ARM state's places there; the next row, where an instruction's code ends. They take no lock: a vCPU asks
    /// at every stub and fault, about the unit it left, whose memory rule 5 keeps until it is quiet. Whoever asks for another address must know as much.
    pub unsafe fn origin(&self, host: u64) -> Option<Origin>;
    /// The page now of a unit that `origin` once named for a host address: it may have moved to another address. All else is as it was, so whoever keeps an answer
    /// need not ask again, which takes thousands of instructions. `None`: the address may be another unit's by now.
    pub unsafe fn still(&self, unit: UnitId) -> Option<Key>;
    pub unsafe fn behind(&self, o: &Origin) -> Option<Origin>;              // behind a unit's last instruction there may be other code: compare `pc`
    pub fn met(&self, o: &Origin) -> bool;                                   // an access was done by hand for its tag, or a branch met another pointer; true: the unit is dropped, and others are to do without help
    pub fn met_unknown(&self, o: &Origin) -> bool;                           // the same for a branch by a pointer that couldn't be read when the unit was made: true at the first time
    pub fn tagged(&self, frame: u64, to: &mut Vec<u16>);                     // the words of a frame for which that is so, until its bytes change: for `translate`
    pub fn known(&self, k: &Key, to: &mut Words);                            // adds the words that the page's units can be entered at: for `translate`
    pub fn split_at(&self, k: &Key, word: u16) -> bool;                         // the page's units end in front of the word from now on, and those that go on through it go; false: it is so already
    pub fn is_split(&self, frame: u64, word: u16) -> bool;                   // whether that was so: no unit of the frame goes past the word
    pub fn splits(&self, frame: u64, to: &mut Words);                        // adds these words of a frame, and those where a region was placed, until its bytes change: for `translate`
    pub fn look_up(&self, t: Table, pc: u64) -> Option<u64>;                 // the host address that translated code would find in the table; takes no lock
    pub fn enter(&self, t: Table, to: Found) -> bool;               // writes an `Entry`; checked in the same way, as a drop can come between `find` and here
    pub fn drop_frame(&self, frame: u64) -> Moment;                          // the bytes may have changed: IC
    pub fn drop_frames(&self, frames: RangeInclusive<u64>) -> Moment;        // the same for all that begin in a range
    /// The same of some lines of 64 bytes in 16 KiB of memory, by who has come to the `dsb` behind its `ic ivau`s: drops each unit made from words in one of them, if any word that it was made from is another now, and
    /// nothing else. No page goes to sleep. `read` copies words from a physical address on, or says that it can't.
    pub fn drop_lines(&self, lines: &Lines, read: impl FnMut(u64, &mut [u32]) -> bool) -> Moment;   // Lines::of(pa), Lines::add(pa) -> bool
    pub fn is_written(&self, frame: u64) -> bool;                            // `drop_lines` was asked for the 16 KiB with the frame since they were last dropped by frame: a program writes code there itself
    /// `ic iallu`: has every page copied before it copied again, as if every frame had been dropped, then drops the units whose words differ from
    /// memory, a few at each taking of the lock.
    pub fn drop_changed(&self, read: impl FnMut(&Key, u32, &mut [u32]) -> bool) -> Moment;
    /// Addresses mean something else now, for all vCPUs, in every space or in these and wherever the mapping is global: a TLBI by address. Who wants to go there walks first. Nothing is dropped.
    /// With more than 64 pages of code there, whosever they are, all runs of these spaces with an address in the same tables of the last level are forgotten.
    pub fn unmark(&self, spaces: Option<&RangeInclusive<SpaceId>>, va: RangeInclusive<u64>) -> Moment;
    /// The same, but the vCPU that does the TLBI keeps its marks if its tables, those of the space that it goes by, still lead to all that is named.
    pub fn unmark_by(&self, sender: Option<Sender<'_>>, spaces: Option<&RangeInclusive<SpaceId>>, va: RangeInclusive<u64>) -> Moment;   // Sender { cpu, look }
    /// Whether such a TLBI has nothing to do, as no code is at these addresses. Without a lock.
    pub fn has_none_at(&self, va: &RangeInclusive<u64>) -> bool;
    /// All that was found in these spaces at these addresses is forgotten, by every vCPU or by one: a TLBI of an ASID or of everything, one of a vCPU for itself alone, or other tables for the space.
    pub fn forget(&self, cpu: Option<usize>, spaces: RangeInclusive<SpaceId>, va: RangeInclusive<u64>) -> Moment;
    pub fn go_to(&self, cpu: usize, space: SpaceId);                         // the vCPU goes by what it has found in that space, from now on. It is in no code, and EL0's return stack is empty
    pub fn backed(self, entries: u32) -> Cache;                              // with a second lookup table for each context of EL0's; `Table::second` and `second_offset` say where
    pub fn drop_table(&self, ctx: Ctx) -> Moment;                            // the lookup table of that level that was asked for longest ago, when there is no room for one more
    pub fn tally(&self) -> Tally;                                            // how full it is, and why units have gone
    /// No room, in the code area or in the bytes that the cache may take from the allocator for what it keeps about units (`Cache::taking`): drops a
    /// 64th of it, with what still waits to be freed, and twice as much for each of `tries`, the times that this was not enough for the same unit, up to an eighth.
    /// `len`: `PlaceError::Full` said that so many bytes of code were missing in one piece, and only the units that lie in the way go, or those of 32 KiB if it is less and another vCPU still waits for its own room. The piece is held for a unit of this page (12.5).
    /// Pages on trial go first (12.5), then those that have been asleep for longest, then those awake for longest, those that a vCPU has the mark of last. While the last eighth fills, `place` puts pages to sleep, until an eighth of them sleeps (12.5).
    /// Nothing they were made from has changed, so it overtakes no translation.
    pub fn make_room(&self, key: &Key, len: u32, tries: u32, is_called: &mut dyn FnMut() -> bool) -> Moment;
    pub fn make_room_ahead(&self) -> bool;                                   // for a vCPU without work: drops some pages if less than a 32nd of the room is left, or frees some that went. Whether there was any; `false` too while another vCPU is at it (12.5)
    pub fn give_back(&self, is_called: &mut dyn FnMut() -> bool) -> Moment;                                       // the same of the bytes alone, though there is room: when the host's memory is short
    pub fn free(&self);                                                      // frees what was dropped and what no vCPU can be in any more, which else goes by and by, as units are placed
    pub fn quiet(&self, cpu: usize);                                         // this vCPU runs no translated code now, and its return stacks are empty
                                                                             // from here on it uses no address, Found or ExitId from before
    pub fn tables_dropped(&self) -> u64;                                     // after a `quiet`: a Table asked for since this was the same number is still good
    pub fn away(&self, cpu: usize);                                          // the same, and it runs none until its next `quiet`
    pub fn passed(&self, m: Moment) -> bool;                                 // every vCPU has been quiet since: the memory may be used again
    pub fn go_in(&self, cpu: usize);                                         // before a unit is entered: from here on a `dsb` waits for this vCPU. Then a full barrier, then
    pub fn missed(&self, cpu: usize) -> Option<Moment>;                      // the latest moment that was waited for, if it was not quiet since
    pub fn come_out(&self, cpu: usize);                                      // out of translated code
    pub fn let_go(&self, m: Moment) -> bool;                                 // nobody is in translated code who has not been quiet since: the `dsb` may return
    pub fn is_behind(&self, cpu: usize, m: Moment) -> bool;                  // this one is there, and has not
    pub fn who_is_behind(&self, m: Moment) -> (u64, Moment);                 // those `let_go` says no for, and the moment each of them is behind until it has let go. After a TLBI by marks: only who lost one, and now and then who keeps a page from being used again. The caller interrupts them all
    pub fn waiting_by(self, waits: Waits) -> Cache;                          // the name of the vCPU that asks, and a turn of a wait for the one that has a lock, by its name
    pub fn pause(&self);                                                     // and here, by whoever waits for others in a loop of its own
    pub fn find_host(&self, host: u64) -> Option<(UnitId, Row)>;             // for any address, under the lock; also in a dropped unit, until its memory is used again
}
```

**A guess** is what a branch to an address in a register remembers: `mov rcx, pc; cmp rcx, rax; jne other; jmp code`, in memory of its own that goes with the unit. Its jump is an exit of the unit like any other, with a stub of its own
behind the comparisons: linked, straight or by a gate, cut and linked again by the same rules. A place has such a stub too, which calls `Site`; only one that has asked has a record elsewhere. A place asks at its first turns, twelve at most, and remembers an address that comes for the second time within three turns, four addresses at most;
from then on, what is no guess goes to the lookup and asks nobody. Whoever has the lock writes a guess where nobody runs, and leads there by one store of a displacement. No guess is written again, but where its page goes to another address: nobody is in the unit then, and the addresses move as far as
the page, as its exits do. The translation file has the places and no guesses.

**A page's code belongs to no program.** All that have the frame at that address, in that context, run the same units, and the kernel's are no different. What belongs to a program is the way there: **a vCPU enters a page only after a walk of its own, in the space it is in, since the last TLBI for it** (section 9, rule 3). For a global mapping, a walk in any space is one.
Where the cache is `marking`, as the monitor's is, a unit is entered from elsewhere by a gate that asks for that: `cmp byte [rbp + the marks + the number of its run], 0; jne entry; mov rax, pc; jmp Walk`. `enter` and `link` make the gate when the first comes to that entry, and it goes
with the unit. **That of a unit's first entry lies right in front of it**, in the first 16 bytes of the unit's memory, which begins with a cache line: so the translator knows where in a line each piece of a unit will be (`unit::BEGINS_AT`), and has loops of a few instructions lie in one. It is `cmp`, and `je` to the other two instructions, which are at the memory's end. An open one goes on into the unit, with no jump and no other line. The other entries have theirs in lines of the code area apart from units, two to a line. So has
the first, if its page fell asleep while somebody may still be in the gate in front of it. Lookup tables and links hold the gate. `Found.host` is the entry itself, for a vCPU whose way there has just been looked at. A gate changes `rax` and the flags, which mean nothing where a unit is entered.

**A run is some of the pages of one context whose addresses one last-level table is for**: 32 MiB, and 1,024 pages at most. It has a number below 2^17 while it has pages, and each vCPU one byte for each number, its `MarkSet`. **The mark says that this vCPU, in the space it is in, has found every page of the run by walks of its own, since the last TLBI for each.**
So links inside a run are straight, and a program's jumps from one of its pages to the next cost nothing.
**Of EL1's pages all in one half of the addresses are one run**, however many: every vCPU has the kernel's code, and it hardly ever changes, so nothing in it asks. A page that comes there, or a TLBI for one, costs each vCPU one ask for that page.
- **`find` sets the mark, and nothing else does.** It has `look` walk to the page that is asked for, and to those of the run's others that this vCPU has not read: the run keeps the last 32 pages that came or had a TLBI, and how far each vCPU has read in each space. Who is further behind looks at all.
- **Several runs may be for the addresses of one table**, as programs have the same library beside others that differ. A new page comes to a run that the vCPU has the mark of, or else to one whose every page its tables lead to, or to one that its table leads to some of, if nobody has seen yet that it lacks others. If there is none, it gets a new one.
  **Pages that a vCPU does not find leave the run together, for the run whose pages the same tables lack, or for a new one.** Each run knows the last four tables by which some vCPU has not found its pages (`Lacked`). As a kernel takes entries away and each program has them back by itself, there are always some that one table lacks; with a new run for each such group there would be more of them for as long as macOS runs. Whoever has the mark of the old one has found them all, so it has that of a new one too, and nobody lets go of anything. Of a run that was there before, those lose the mark that have not found the pages. Links between the two go to gates from then on. They leave one at a time, and before one does, the straight links of others to it are sent to its gates some at a time, as there may be thousands: whoever waits for the cache's lock gets it in between. **The page's gates stay, and ask for the new run's mark from then on**, by one store of four aligned bytes each. So the links and the lookup tables' entries that lead to them stay too, and nobody has to ask the runtime for the way again. A page that follows the first takes the new run's mark from every vCPU that has lost the old one's meanwhile. So in the end a run is what always goes together.
  Thousands take tens of milliseconds. So the vCPU that has them part asks after each step, with no lock held, whether something waits for it (`Walks::is_called`, which asks `Host::is_called`). If so, and it has done four, `find` finds nothing, the rest stay for now, and it asks again behind that. What other vCPUs see then is what they see between any two that leave: whoever has the old run's mark has the new one's too, and runs from both. The one that asked has neither, and gets the old one's only once every page that it lacks has left. Its next ask has the rest leave for one more run, four steps at least, so it ends however often something waits.
  The fewer leave, whichever these are. A vCPU that finds the page it needs but none of the next 16 looks no further: that page alone leaves. If nobody has the run's mark any more, it goes to the run that the vCPU has the mark of, or can have, and to one of its own only if there is none: a program has ended and begins again, or a kernel took the entries of many pages away at once, to see which are used or to have their memory, and they come back one by one. So that costs as much for each page of a long run as of a short one. It goes there awake, by the same steps as one that follows others, so what leads to it and what it leads to stays linked. The vCPU walks to it once more with the cache's lock, and keeps its mark; the others look at that page. Links between it and the rest of its new run are made straight as for a new page.
  **Those that a TLBI was for since they came fall asleep instead**, and wake in the run that they are found from. A kernel takes the access flag off some pages of a library at a time, and in runs of their own they would stay apart for as long as anybody runs them: after ten minutes of macOS a vCPU had twice as many runs to look at behind a range TLBI, and a gate is at each way from one to another. If only one program lacks such a page, it sleeps once, comes back without that note, and then leaves as above.
- **A TLBI by address takes the mark of the page's run, and leaves the page awake** (`unmark`): links, table entries and every `Found` stay, and each vCPU walks once, to that page alone, before it enters the run again. A page that comes to a run takes the marks of the other vCPUs in the same way.
  **The vCPU that does it walks at once** (`unmark_by`), and if it still finds the page as the run has it, by the tables that it uses at that moment, it keeps its mark, and nobody waits for it. A kernel names a page that has not gone anywhere where it has only set the entry's access flag or its rights. It takes no other mark back: whether another vCPU uses the tables of a space, that one knows alone.
  One of an ASID, of everything or of one vCPU for itself alone takes what was found in those spaces (`forget`), and the vCPU looks again before it goes there: at the table that it knows the run by, or at the run's every page.
- **A new page is reached by gates until every vCPU has been quiet since it came**: one may be in the run that has not found it, or in the page since before it slept (`Page::came`). Then the links there are made straight (`straighten`).
- **What was found is kept for each space**, and `go_to` puts the marks of another where gates read them. Those of `GLOBAL`, for EL1's contexts, are always there.
- **What EL0 finds by global mappings it has found for all programs** until a TLBI, as the TLB of an ARM CPU has it, and macOS maps its libraries so. Runs of such pages are apart from the others, and a vCPU has one mark for each, in the space `COMMON`, which is always there too.
  So a switch, or a TLBI of an ASID, takes nothing of them. One by address does, and one of everything, as does another TCR, SCTLR.M or TTBR1. A page of such a run that a walk finds for one ASID alone goes to a run of the other kind, and stays there until it sleeps again.
- A vCPU that is in a run as its mark goes lets go of it at its next `quiet`, which the `dsb` waits for, and then goes on by an ARM address, so through a gate or by `find`. Gates, `follow` and `follow_in` read the marks without a lock.
- **Asking takes no lock that all share.** Each run has one, for its pages, its log and which sets have its mark, and each vCPU one for what it has found. `find` finds the page without one as well (12.8). It reads what is new in the run, walks with no lock, and then looks a second time, with both: is the page still of the run, has nothing come to the log, and was the vCPU not made to forget anything? Then it has the mark. Else it goes on with what is new, and after some rounds keeps both locks during the walk.
  **A vCPU knows a run by what its table says.** When one has looked at all pages of a run, the run keeps what the last-level table said of them: which table, what those above it take away, what the registers say of tables, as a number (`Said::means`), and each page's entry, with the end of the run's log (`Says`). When one looks at a few pages, as a TLBI named them or they are new, what the table says of these takes the place of what it said. Each vCPU keeps the one that it got the mark by, so that it gets it again without a look at the run, whose lines others write. Whoever hasn't the mark walks to its table once and compares all that (`Host::compare`): with its own, or, if that isn't the last word or it has none, with the run's, whichever vCPU's walks these were. If it is the same and the log hasn't gone on, all pages are found as by whoever looked, as nothing else has a say. No TLBI makes that void: it says that tables may say something else, and the walk behind it sees whether they do. Else it looks at the pages, as if it knew nothing. A run whose last page has gone comes back to nobody: its log stays as it was, but its number is free for another run. The kernel's runs are of several tables, and keep this of each: a kernel that does a TLBI of everything as it changes programs, and has 1,400 pages of code, has its run again by that many words and a walk to each table. What a kernel has in larger mappings is in no such table: of each one, `Says` keeps how one of its pages was found, and a walk to that one tells whether all others are there still. If it is for more than 32 MiB, the vCPU notes it as below before the walk. As it is whoever looks at a page that notes whether the kernel has code for one ASID alone, `Says` tells it to who doesn't look.
  **What a TLBI for a range or a space takes from a vCPU, it gets back at once** (`Cache::give_back_taken`), as soon as it has found some page of EL0 again. macOS sends one as it goes to a program that has other libraries at the same addresses, and later one for the way back. And as a program ends, it sends ranges to all vCPUs for all that this had, by its ASID. An address in a TLBI names global entries as well, so all vCPUs lose what the programs have in common, where nothing changed. They get that back too, if the range names whole tables. It is a walk like any other, only sooner than somebody asks for the page, as an ARM CPU may do one too. A run that is lost so stays in the vCPU's list, without the mark, and to all else it is one that the vCPU has not looked at. Those that the tables don't lead to now wait there for the next such TLBI. **Only runs that are used come back so**: one that nobody has come to without the mark in eight looks (`CHANCES`) is passed by, and its code asks for the mark at a gate as it is entered. A run that has its mark is used without a word to anybody, so one that is always used is passed by too: if it is asked for in the first eight looks that pass it by, it gets twice as many as before, up to 128, and eight again if later. With little memory a guest's runs part for hours, and a vCPU knows thousands. The vCPU looks for 64 runs at a time, by one walk to the table above the last level for all that are below it. Nothing of that table is kept for the next 64, and `Vcpu.times` is read before the look and compared behind it, with the end of each run's log.
  A TLBI by address takes the run's lock and then, one after the other, those of the vCPUs that have its mark; `forget` only the vCPUs'. The order is the cache's, a run's, a vCPU's. Which run a page is of changes under the cache's lock.
  **A TLBI has the cache's lock only to see which pages are at its addresses, by which mappings, and of which runs.** It takes the marks without it. A page that isn't in its run any more by then has gone to another one, or fell asleep: so the TLBI looks for all of them again. One for addresses with many pages of code goes by runs, and has the lock again at the end to see whether there are new ones.
- **A TLBI by address takes no lock where there is no code**, which is nearly always. For each 32 MiB of addresses there is a count of the pages that exist there, and of those that were dropped and may still be run, and one for each page of 16 KiB. They go up before anybody walks to the page, and the TLBI reads them behind the write of the table: so if one is 0, whoever comes later walks by the new table.
  A mapping larger than a page would be missed so. The first to find one in some 32 MiB notes it and walks again, and from then on the count of these 32 MiB speaks alone. If it is even larger than that, each such TLBI takes the lock for as long as some vCPU may go by it: each vCPU notes that for itself before the walk that counts,
  and a TLBI that finds it noted looks whether the vCPU still has a run that it found so. The firmware's blocks of 1 GiB are such mappings, and no kernel's that has tables of its own.
- A number is given to another run only once every vCPU has been quiet since the last page went. In the monitor the marks lie behind the vCPU's return stack, and ring 3 can only read them.

**Each context has one lookup table** (`Entry`) of 65,536 entries, for all vCPUs and all programs. What is in it leads to gates, so a switch or a TLBI changes nothing there, and one program's entry is shut for another that has something else at the address. That one walks, and writes its own over it. A link is not written over: one that a program has made leads each other one to a gate that is shut, and by the lookup table on to its own page.
There are so few contexts that all their tables are always right: a drop takes the unit out of its table at once, as a gate only knows the run and not whether its own unit is still there. With the MMU off, an address is found as itself, in the same tables.
**A page of 4 KiB and one of 16 KiB that begin at the same place are two frames.** Kernels with 4 KiB pages say of 16 of them or of a block that they are one mapping, and later split it. What was made of the large page goes on behind the small one's end,
where another page may be then. So a host names a frame by its address and its size (`cache::frame`), and after an `ic` it drops both.

**In the monitor each context of EL0 has a second table behind it**, of up to 262,144 entries, where the code of `Lookup` looks when the first has nothing. It is for two kinds of addresses. One is what others have pushed out of the first table, as its place there goes by the 16 lowest bits of the address in words, and by more of them in the second (`second_offset`).
The other is units that nobody has gone to yet: each unit that is placed in a page that is awake is written there by the gate in front of it, if the place is free. Otherwise the first call through a register to each one costs a way out, though the unit may be there since its page came from the file. Whoever gets to an address by the runtime writes both tables. A drop takes an entry out of both.
Ring 3 can only read them. So a jump that finds its address in the second goes there and leaves the first as it is, but each 128th one leaves for the runtime (`Cpu::seconds`), which writes the first. What is jumped to often is there soon, and what isn't pushes nothing out. EL1 has no second one: it leaves for want of an entry 25 times less often on macOS, and has 16 contexts.

**An `ic` of EL1 drops no unit, it puts the frame's pages to sleep** (EL0's: section 9, rule 8): the links from and to other pages, the table entries and every `Found` of them are cut, and the vCPUs let go of them, as if they were dropped. A page that is asleep has no run and no gates. The first to come there compares the words that each unit was made from with a new copy of the page, for all
that was made from the frame, and those that differ are dropped. So a host that puts other bytes in a frame says so with `drop_frames`: `unmark` and `forget` are for an address that means another frame. Kernels do both far more often than code changes: Linux with each fork, and macOS with `ic ivau` for each page of code it brings in.
A new page is asleep too until its first `find`. A cache without marks can't tell who has found what, so there `unmark` and `forget` put the pages to sleep as well.
**A page moves to where it is wanted next.** Programs are loaded at another address each time, and the next process with the same program would have all of it made anew. So when `find` has nothing for a frame at an address, it takes a page of the frame that is
asleep at another one, in the same context, once every vCPU has been quiet since it fell asleep. Those that are awake, but that no vCPU has a mark for or can still be in, are put to sleep at the same time: the next that comes has one. There may be some with thousands of links, so the vCPU asks in between whether it is called, and leaves the rest to the next that comes. If some vCPU has not been quiet since the page fell asleep, or since the last mark went for one that is awake, `find` notes that (`Moments::want`), and the next `dsb` with a moment to wait for interrupts those vCPUs too, once: a vCPU that stays in its code is quiet at no other time. So a frame has as many copies as programs run with it at once, and up to two more. The page gets the new key, and each `Reloc::GuestPc` in its code goes up by the difference. Links inside
the page stay. It is still asleep then, and `find` asks of it what it asks of each: that the vCPU's tables lead there, and bytes that nobody has said to have changed. Nothing leads to the page by its old key any more:

| What knew it | Why nobody follows it |
|---|---|
| Lookup tables, gates, links from other pages, a `Found` or an `ExitId` somebody holds, return stacks | Gone since it fell asleep, or not used after a `quiet` |
| Lists of pages by address, for a TLBI | A page that is asleep is in none; it comes in by its new key as it wakes |
| Its old run, and what vCPUs have read of it | It left the run as it fell asleep, and comes to one by its new key |
| The drop that waits for it to be left, by the old key | It has passed, so whoever finds it waits for nothing |
| A program that comes back to the old address | It finds nothing, as after making room, or another page of the frame. It has the page whole or not at all, as a page moves under the lock |
| Marks of a frame: changed bytes, digests, words that met tags; `Kept`'s | They go by frame and digest, and are the same for all |

**Of the words that a unit was made from, the cache keeps their SHA-256 digest** and compares that; of up to 8, the words themselves. `Origin.instruction` is there only for what the CPU or a stub may leave the unit for: system and
floating-point instructions, any with a `Reloc::Stub` in its row, and the loads and stores of a region; `None` for other arithmetic and branches. A host that shows code reads the memory for those.

**The word of any other load or store is read again at the fault** (`Host::word`), as few of them ever fault and all of them were a tenth of what the cache kept. It
is the one that a fetch would find then, in the frame that the unit is from. That is the unit's word unless the guest has written another one and not said so yet, and then ARM lets
the vCPU do either. So all that is done for the fault goes by the word that was read, but it has to be a load or store that reaches the address and goes in the direction that the CPU was refused, or the guest would be
told of a fault that neither instruction has, again and again. If it isn't, the page is copied and compared with the unit's digest: the unit is right, and with it the copy's word, or it goes and
the vCPU goes on in another at the same address.

**Two addresses, two areas.** The cache writes code and tables through an address of its own and hands out another, where both rings can only read (and run) them. EL0's and EL1's
code are in separate areas, as SMEP keeps ring 0 from running ring 3's pages. No link crosses from one to the other. Units are placed at multiples of 64.

**The translation file** (`cache::store`) keeps translated code across starts. There is one for each VM, beside macOS's disk, and macOS never sees it: it is no device of the ARM
machine. It fills by itself with what is translated while the VM runs, and what a second round makes of hot code comes into the same file later. It has a fixed length and is sparse. Its first two
blocks of 4096 bytes have a head each, written in turns. Then come a table that says where each page's records are, with a filter in front of it (`cache::store::table`), and a ring of batches (`cache::store::ring`), each written whole at a multiple of 4096:

| Part | Contents |
|---|---|
| Header | Magic with the form's version, the identity, the batch's place, length, number of records, a 64-bit sum of these and the index |
| Index | For each record, in 40 bytes: a 64-bit hash of the 16 KiB ARM page, a sum of the record, its place in the batch and the identity, its context, its length, the number of the start that wrote it, its kind, and by a hash of six bits at which words of the page its units are entered |
| Records | One after the other: units made from a page in a context, each as an `Image` without its words, or what is known of the page |

- **A page is looked up by its hash** (`PageDigest`) when it is first run, and only then are its records read and their sums checked: those alone that may have a unit for the word that is asked for, one of them mostly, though other starts may have made many of the page. A sum finds what disks and machines that stop do: zeros, an end that is missing, bytes of an earlier file or of another record. It is no help against somebody who writes to the file on purpose, who can write to the machine's disk as well.
- **What a program writes itself isn't kept**, nor looked for (`Cache::is_written`): an engine's code has other addresses and constants in each start. Of 25,634 units that Bun's own code needed in a second start, the file and what was at hand had 88.
- **A unit has one form, the `Image`, in the file, at hand and on its way into the cache**: a run of bytes with what the cache keeps about it (its entries in 2 or 3 bytes each, the digest of its words, its rows in some 1.5 bytes each, their register maps, the places of its page's address),
  its ways out, its relocations and its code. It is little-endian, has no pointers, and nothing in it depends on a space or an address. So a unit is packed once, when it is made, and placing it copies its code and its notes, and goes once through its ways out and its relocations.
- **A record is of one of five kinds**, and a kind that the monitor doesn't know is passed over. *Quick*: the units that were made when somebody needed them. *Optimized*: one unit made with more care (`Kept::add_optimized`). At each of its entries it is found before any quick one, whichever is newer, until
  words change that it was made from; of two the last one counts. *Anew*: quick units that stand for all quick ones of the page before them, which a start then doesn't read (`Kept::units` gives those that there are, `Kept::renew` takes the new ones). *Region*: a unit made from up to 8 pages, with the distance and the digest of each, in a record of the page that it is entered in (`Kept::add_region`; of two for an entry the last one counts). `Kept::regions` gives those of a page, whichever of theirs it is, once the first one has been asked for: so whoever asks for each page as it comes finds a region by the last of its pages. Whoever places one compares the words. *Profile*: up to 512 bytes of what earlier runs of the page have shown (`Kept::profiled`), which the store doesn't look into; the last one counts. Units are good for one identity alone, but a profile is for any, so profiles are in batches of their own with an identity that never changes,
  and whoever writes one says in it by which rules.
- **The quick units that one run made of a page are one in the file** (`image::join`), but for units that were made from other words and what is more than 64 KiB of code: with the entries of all, the newest unit's where two have one, and with the branches from one to
  the other going straight there. So a start finds, checks and places it at once. It is dropped as one, too, if one of its words changes.
- **What was read, and what is translated in this run, stays at hand**, what was asked for longest ago going first, so the next process with the same page, or a page that comes back after it had to make room, has it from there.
- **The hash only says where to look.** A unit is used if the words it was made from are the ones the page has now, by their SHA-256 digest. So two pages with the same hash, and a hash taken a little too early, cost time and no more.
- **A batch's place** is a number of blocks that only ever goes up; what is left of it by the ring's length says where it lies. The batch has it in its header, so one that was there a round before is not taken for one that is there now. A head says between which places there may be batches, and
  a little more than there are, so not every batch needs another one. The one that a run writes last says it exactly.
- **The table is on the disk, and a start doesn't read it.** It has a block of 4096 bytes for some 32 to 64 of the file's, and takes disk only where something was written. A page's hash, mixed with the identity, says in which block its rows are: 40 bytes for each of its records. A block has 102, and when it is full the oldest go. It has a sum of its own, and one
  that is torn or damaged counts as empty. Rows only say where to look: the record's own sum decides.
  - **The rows of the newest batches are in memory alone**, as each batch has an index of its own. When there are some ten thousand, a vCPU that has nothing to do takes them to the table, 16 blocks at a time, and only then does the next head say up to which place the table has them. So a start needs the rows of the batches behind that, and none before.
  - **A list has the rows of many batches in one piece**, some 1,000, so that a start doesn't have to read the index of each: there were 1,500 after one login of macOS. It lies among the batches as one that has no records of its own, and says which places it is about and where the list before it is. The head names the newest one. A run that ends
    writes one for what is left. A start goes back from list to list until it is at what the table has, and reads the indexes of the batches behind the newest one, which are few. If a list is damaged, or was never written, it reads the indexes in its place, one batch behind the other.
    A crash at any moment costs no more than doing it again. If the disk doesn't take one of these writes, the run tries no more, and the next start has the rows from the batches.
  - **Only as many blocks are in use as the rows need**, a power of two, with some 17 to 34 rows in each, as the rows of a page are all in one block, and a page may have dozens. When that is too few, each gets a second one, for the pages whose hash has one bit more. So the table of a file with little in it is small, and lies in few places.
  - **The filter is in memory**: 1,024 bits for each block that is in use, 4 MiB for a file of 8 GiB and 33 for a full one of 64. It tells for nearly every page that the file doesn't have that this is so, without a read.
  - **The rows of the blocks that a run has looked at or written stay in memory**, up to a bound: a page's hash is as good as a random number, so without them nearly every page, and every step of a merge, would read a block of 4096 bytes for some 100 bytes of rows. They take 4 MiB for each GiB of the file, and with 4 GiB for the monitor 16 MiB have room. The block that nobody has looked at for longest goes first.
    What the monitor writes is there before the next one looks, and what was read before a write is not kept. If all of the table's rows have room, 16 blocks beside each other are read at once.
- **When there is no room left the oldest batch goes**, some at a time and before the room is needed. What this run has asked for of it goes behind the newest once more, once in a run, and so do optimized units, regions and profiles that one of the last 100 starts has asked for. So a full file keeps what is used, never has to begin anew, and
  isn't written all the time.
- **What older translators made leaves the disk before the ring is full.** A monitor with another translator than the file's last one can't use the units that are there. Those of the translator before it stay: a machine that was suspended with that one may go on, and a user may go back
  to it. The parts of all older ones are given back to the host as holes, by a vCPU that rests, some batches at a time, from the second minute of a run on. Profiles and lists stay, as they are good for any. The head says behind its other fields which translator was before this one, and from which place on
  units are this one's, with a sum of their own. The monitors up to 0.1.0-beta.2 neither read nor write that, but every head says who wrote last: so a monitor with another translator than that one knows the one before it at once, and one with the same gives nothing back. **Whoever still counts on a batch that went reads zeros**, and the sum of a record in it is wrong, so
  its page is translated anew: that is so for a machine that goes on with an older monitor, and after a power failure at any moment. If the disk had the head by then and not all of the holes, what is left of those batches stays until the ring comes round to it.
- **The head says how the last four runs ended that were short of room** (`cache::store::Ends`), behind all else and with a sum of its own: for each one number of the monitor's, which part of its memory should have been for notes about code, for a machine of one size. The monitor
  reads both heads before it divides its memory, and nothing of the file but these. A monitor that knows nothing of it leaves zeros there. Where it is lost, or wrong, the memory is divided in another way, and nothing else is.
- **What may wait for the disk is left to vCPUs that rest**: they make room in a full file, 64 MiB ahead of need, and take rows to the table, some 100 microseconds at a time. A vCPU with work only hands batches over, which reads nothing of the file, and if there is no room it leaves its units waiting. It does the rest as well only if
  nobody has rested since it did so last, or three quarters of the room for waiting units are full. If that is used up, new quick units aren't kept, and are offered once more when a vCPU rests; what was made with more care, and what is used and has to move, still has room then.
- **What this run has written it can read again**, as soon as the host says that it is there. So the cache and the units at hand may have a page go at any time: it comes back in some tens of microseconds, and nothing is made twice for want of memory. What is still on its way is found there. If the disk took a batch only in part, it counts as never written.
- **What is wanted of the file is copied to where it is used, and only then checked and used** (`cache::store::Fetched`). All records of a page are asked for with one call (section 8). If the host has them in its memory, that takes some 10 microseconds, as long as copying what is known of the page. If not, they come from a disk, and
  whoever wants them asks again for up to 300 microseconds. If they haven't come by then, the vCPU goes on without them, as if the file had
  nothing of the page, and translates by itself; the next one finds them, or goes on at once. While a record is on its way nobody asks for it at each unit that is made: again only after 200 microseconds, or an eighth of the time that it has taken by then. So a slow disk costs time in which code runs, and never a vCPU that stands still. What a vCPU at rest needs of the file for its work, such as the oldest batch, is asked for in the same way: it does that another time.
  **So that few are late, a start has the host read ahead what the last one wanted**: a login of macOS wants 1.3 to 1.7 GiB of units, from all over the file however large that is, and 95 % of that is what the login before it wanted (`cache::store::last`).
  Each run notes which 64 KiB of the file and which blocks of the table it wants in its first minute, and which are the first 256 MiB of them, as a profile of a page that no code has. The next start hands them to the host, those first, up to some 60,000 ranges, and behind them the batches that came since that run began.
  Where there is no note it is all of the table and the newest 4 GiB. The newest are left out where another translator wrote last, or has written before and there is no note, as after an update: its units would be read for nothing. The filter is read ahead always, and the table as a whole if it has no more than 32 MiB.
  A machine that goes on from its state wants other parts and has a note of its own (`cache::store::Begins`). It hands over what that says first and the last start's behind it, and a start never reads the other's note.
  Nothing of the file is kept as it is there, as the host's memory has it already. What was read while a list wrote to the same place is read again.
- **Units that were made while it wasn't known whether the file has them stay at hand**, and go to the file once a vCPU rests and has seen that it doesn't. What is known of a page stays as the file has it if a run couldn't read it in time.
- **A unit is good at every address.** So `Translate::translate` is not told the page's address: what needs it has a `Reloc::GuestPc`.
- **Units are kept for whoever would make the same.** The identity is five numbers: a digest of the sources of `xlate` and of those of `image`, each with all crates that it depends on, the compiler and the flags they were built with (`MADE_OF`, which their build
  scripts take, so nobody has to think of it; without what the compiler doesn't read: tests, and the modules of a feature that is off, such as the optimizer's); the translator's settings; the features of the host's CPU that it may use; and those that the guest sees. So a monitor in which something else has changed goes on with the file, and one with a changed recipe begins
  its own part of it. The head has the identity of whoever wrote last, and the monitor logs at the start which parts are other.
- **A wrong unit in a file outlives the mend of the fault that put it there**, if that was not in the translator: in the runtime, say, or in the cache. So whoever mends such a fault raises the last byte of `cache::store::MAGIC`, and all files begin anew.
- **What is torn, damaged or of another identity counts as not translated yet.** So a crash costs the last batches and never correctness, a file of zeros is a good one, and neither a
  macOS update nor another CPU needs the file cleared.
- **Code runs from the cache's memory, never from the file.**
- `cache::store::Kept` is the file while a machine runs, shared by all vCPUs. `Runtime::keeping` has the loop ask it for a unit that can be entered at a word before it translates, and hand it each new one. The file
  gets up to four units for a word, each made from other words of the page: a digest can be from before a write that is not followed by an `IC` yet. A host gives it two small traits: `File` (`size`, `read` into a copy, and `look` for the same without a wait for a disk) and `Sink` (`hand`: a list of writes, ranges to give back and ranges to read ahead; `ready`: all of the last list is done with; `took`: its writes are there). A batch has
  64 KiB or a little more, as to make one takes a vCPU a while. It leaves once half of `Room::waiting` is on its way, with the pages that got nothing for longest, so that a page is not strewn over the file and a start reads it in few pieces. The rest leaves
  with `Kept::save` when the machine ends. While the host is not ready the rest waits. What the file is late with at the end is waited for as
  long as `Kept::wait_no_more` wasn't called, half a second in the monitor: then new units go there without it, though the file may have the
  same, and the oldest batches make room for them with what could not be read of them.
  Of several units for a word, the last one in the file is asked first, and those that `Kept::outdate` names are not asked again in this run.
- **A unit of the file is placed when it is asked for.** It has all that was made of its page at about the same time, so what ran together comes together. The page's other units in the file are mostly for other programs, or for later: to
  place and link them with the first took the cache's lock for so long that four vCPUs waited for each other. **What this run made of a page is placed all at once** when the page comes to another address, or back (`Kept::all`, `Cache::place_more`), as those are single
  units: each by itself would cost its first jump a walk, a copy of the page and a search. Of units that have a newer one at each of their entries none is placed. What never runs takes memory, so this ends where a quarter of the room for code or for notes is left.
- **What is kept in memory is bounded**, each part as `Kept::open` is told (`Room`): the units at hand, those that wait for the host, the words that pages' units are entered at, the rows that the file's table doesn't have yet, and those of its blocks that a run has looked at. What comes past that is
  not kept, nor is anything while `Sink::room` says that memory is short. The runtime asks before it makes a unit (`Kept::has_room`), as no request for one can be refused: `xlate::MOST_BYTES` are what it takes at
  most. If memory is short, the units at hand go, and then up to an eighth of what the cache notes, a 64th at a time (`Cache::give_back`). No batch or record needs much more than 1 MiB in one piece. The monitor's shares are in its module `shares`.
- **Whoever makes a unit doesn't read the page's others for it.** It needs the words that they are entered at (`Kept::known`, or `Kept::unit_or_known` for whoever looks for a unit first: one hold of the lock for both), and a small list by itself has these once all of the page's units were read. As long as it is there, a word that it lacks
  isn't looked for in the file either. A word stays on it when its unit goes, which costs a look. When other units take the place of a page's (`Kept::renew`), or a word of the page changes under them (`Kept::outdate`), the list goes, and the next one is made from what there is then.
- **A unit may be in the file more than once**, as one that was still used when its batch left went there again. One of those that are the same is taken.
- **Without a file the units at hand are all there is.** The monitor has them always: a program that starts again, mostly at another address, takes its code from there.
- **It is made on the user's own computer and never leaves it**, as it holds Apple's code in translated form: not shipped, uploaded or put in a report. Deleting the VM deletes it. Deleting
  the file alone costs only time.

### An optimized second version of hot code

macOS spends 80 % of its time in 250 pages of 16 KiB, in 145,000 of their ARM words, and they are the same for all apps: by 473,000 cycle samples of five apps that were opened twice, menus and rest. So a start's
quick translation stays what it is, and those few pages get a second version, made while a vCPU has nothing to do. It is off until macOS is measured to gain by it (`better::IS_ON`), and a monitor without the feature `better` is built without the optimizer, `xlate::better`: so a change of that leaves the units in users' files as good as they were. Monitors with the feature `better`, those of `cargo xtask vm --better`, have it always, with every page hot from its first sample on.

**What is known of a page's code** is its notes: up to 512 bytes for a page and a context, kept in the file beside the units (`Kept::profile`, `Kept::profiled`; the last one counts), by the page's digest. To the store they are bytes. They begin with a version of their own and
lie in batches with an identity of their own, as they say something of the ARM code and nothing of our translator: another build reads them too. They may be lost at any time. Nothing but speed ever depends on them: a wrong note is no wrong answer.

| | How it comes to be known | What it is for |
|---|---|---|
| Which ways have run: two bits for each conditional branch of the page, by the order of their words, "has gone on" and "has jumped"; neither is "not known" | An `int3` stands for a while where each way begins that isn't known, in the quick units of a page that has run already (`Cache::stop_at_ways`). The first vCPU that comes there puts the byte back and goes on, which costs it an exception, once. Some seconds later `Cache::ways` looks which ones are left. So a way that isn't said was not taken, and one that is said may have been come to otherwise, as what is behind a body that a branch leads over. Of a way that leaves the unit its exit says it, which is linked when a vCPU first comes to it. The monitor asks page after page while a vCPU has nothing to do. It puts at most 5000 of them, and a page's, into the code 60 times a second, as a vCPU in known code comes to all new ones at once, and leaves some 1 M there at a time. A page of which nothing was new two times or more is left out of one turn in two at first, and of seven in eight at last. A way known not to be taken gets its `int3` again in a later round, so it becomes known if it is | What never ran lies behind the rest: while a vCPU has nothing to do, the quick units of a page are made once more, with the first ways that are known and then each time that the number of them has doubled, and take the places of the old ones in the file (`runtime::renew`), for the next start |
| Which pieces of 32 words are hot: a number of samples each | [Samples](#samples) | Which page is next |
| Where the calls of hot code led, whatever stub, message or branch lay between, and who called its functions: of each call and each function up to four, by their distance in pages, half the digest of that page and the word, with their numbers | From the samples: the return stack has the innermost call of the vCPU that was stopped | A way goes on there at a branch by a register and at a return, where no link says it, and begins with the call of a short function. A region compares the address, so a wrong one costs time alone |
| Which ways through hot code no second version was faster on: a hash of the usual way's words, their instructions and the optimizer, up to 24 that begin in the page | `improve` said so | It isn't made for them once more, in this start or the next. Another optimizer, or a way that has become another, has another hash |

<a id="samples"></a>**Samples.** A vCPU in translated code has its timer interrupt it 1.25 to 3.75 ms after the last time, at random. The word that it is at then is a sample. No other interrupt is one: what runs in step with a timer, or behind an interrupt, would be met too often. That takes 0.1 % of the time in which ARM code runs, and nothing at rest.
100,000 samples find the 80 %, and a desktop's first start has 86,000.

**Which way.** Nobody records ways: the monitor's `walk` tells them from what is known. It begins where vCPUs that samples met had come into quick units, those with the most first. At a branch of which one side has run it goes there. If both have, the samples behind each say how often it goes which way. A branch by a register goes where it is linked to,
a call to what it mostly comes to, and a return without a call to who mostly calls. If it comes to a page of which nothing is known, that page is asked and this one has its turn behind it. Such a way may be wrong, which costs time alone. A page that an earlier start was often met in has its turn as soon as one sample of this start is in it, by the notes and samples of that start.

**Who makes it, and when.** The monitor's [own vCPU](#own-vcpu), once there is one that has said that it is there. From then on no other does any of it.
- It has no number in the cache, so nobody ever waits for it, and it keeps the rule of those that are `away`: from one lock to the next it holds no address in the code cache, only keys, numbers and copies. So `look_up`, `find`, `known`, `follow`, `origin`, `behind` and `pass` are not for it. It is in none of ARM's address spaces, but in the monitor's own tables alone. **Those are whole before the first vCPU has started, and nobody changes them after that**, but each vCPU its own window, and the heap the one in which it maps single frames one behind the other for a large piece. Such a piece's frames and addresses are used again only when every vCPU, this one too, has emptied its TLB since it was given back. This one does so as it starts, once it has said that it is there, and whenever it attends to an interrupt or waits for a lock. Whoever wants to map or take away any other memory of the monitor's while it runs has to change this rule first. 
- **It takes no lock along to a `breathe`, and holds none for long**, as all vCPUs may wait for it: the log says what placing and splitting took at most. If the host takes its CPU from it meanwhile, who waits naps, as for any other vCPU.
- **It works by a budget**: a quarter of a CPU, saved up for 10 s of a whole one, so that a login has it from the start. It rests as well while the host has too few CPUs (`patience::is_crowded`), and sleeps when there is no work. Who leaves a sample wakes it once 32 wait to be counted.
- **What it makes is of the words that are there.** It takes the cache's moment (`now`), then copies the words, compares them with those that the region was made of, and places it with that moment. A drop takes its moment and is noted in one hold of the cache's lock, and `place_region` asks in the one in which it places whether any was behind `now`. So a word that changed before the copy is seen in the copy, and one that changed later by its drop, whoever made it and whether or not he waits for anybody. If a drop was in between, it looks again.
- **What it places is run by others.** Its code, relocations and stubs are written before anybody can come there; then, by a store of 4 aligned bytes, a link or a gate leads to it, and x86 lets no CPU see the second store without the first. The memory may have been code before: it was given back only when every vCPU had been quiet since the last way there was cut. A CPU may still have fetched the old bytes by a wrong guess. So a vCPU that goes into units runs a serializing instruction, `iretq`, if any code was written, or a jump cut or sent to a gate, since it went in last, as both makers' manuals ask for (`Cache::go_in`, and `cache`'s `fresh`, which says too why one that comes there from another unit needs none). That holds whoever places a unit.

**Without one**, a vCPU that the ARM system has asleep, once it has watched its word, does it on a stack of its own (the monitor's `idle`). One vCPU at a time, the hottest page first, and only while no vCPU makes a unit that it waits for and the host hasn't kept vCPUs waiting for a CPU for more than an eighth of the time.
- It is done only while the heap has 8 MiB more free than has to stay so, and what is known of hot code is given back when it has not. A monitor with less than 192 MiB behind its page tables makes none at all. They take up to 24 MiB and have no share of their own: that comes out of the eighth that is set aside for what the allocator can't use, which is seldom all lost, and 24 MiB are an eighth of 192. If the heap has nothing for the optimizer all the same, that stops in the middle of its work, and no more are made until the monitor starts anew; those that are there stay.
- The samples name the pages. Each step counts what has come and goes on with a page that got news by it: no step goes over all pages that are known, as a login's vCPUs lend 40 ms a second, and while one round over 2,300 pages took longer than the
  samples have room for, four of five were lost.
- `breathe` is called at the head of whatever takes long, with no lock held. From one time to the next it is 1 µs mostly, and at most as long as one unit's making, some 20 µs. There the vCPU goes back to its own stack if an interrupt has come, and whichever has nothing to do next goes on with the work. So whoever wakes it waits for that and not for a CPU that wakes up: 4 to 6 µs and not 15 to 35.
- A vCPU does it only once it has said that it no longer watches its word (`AWAY`). From then on whoever has something for it sends an interrupt, as to one that sleeps, so an interrupt is all that `breathe` has to look for.
- **So the work's stack goes from one vCPU to another at every `breathe`.** Nothing on it may keep what is one vCPU's: a reference from `percpu::me()`, the vCPU's number, its `Codes`. The switch keeps the registers that a function keeps for its caller; the monitor uses no vector registers.
- A vCPU that the VMM stops comes to that by an interrupt, so the one that works has breathed by then, and touches neither the guest's memory nor the cache until it goes on. At a reset and at the machine's end the monitor ends too, and what is half made with it.

```rust
pub fn improve(asked: &Improve<'_>, out: &mut Unit) -> Result<(), No>; // `Err`: why there is none, and at which word; `out` is empty then

pub struct Improve<'a> {
    pub words: &'a [u32],   // copies of all its pages, one after the other. The way begins in the first
    pub pages: &'a [i64],   // how far each is from the first, in bytes. The region is good only where they are at these distances
    pub entry: u32,         // a word that runs often: a loop's head, or where a way through some functions begins
    pub ctx: Ctx,
    pub tagged: &'a [u16],  // loads and stores that have met an address with a tag
    pub plan: &'a Plan,
    pub path: &'a [u16],    // the words that ran one after the other from there on, some turns of a loop
    pub loops: bool,        // whether it goes round; else it is what ran each time that somebody came to `entry`, one time after the other
    pub must_pay: bool,     // refuse a region that by its counts is no faster than the quick version (`No::Slower`)
    pub breathe: &'a dyn Fn(), // called at the head of each instruction of the path, each operation of the region and each quick unit made to compare with
}
```

It takes copies and gives a unit. It knows no address, no lock and nothing of the monitor, so it runs the same in a test. Whatever `path` says, the region does what the words do: a wrong way is only one that is left again.
There is none if the way is too short for one, comes at once to an instruction that is left to the quick version, or the values don't fit in the registers and the vCPU's scratch words.

**A region that is no faster never takes the quick version's place**, if `must_pay` is set. Both versions of the path's words are at hand, so their code is compared: the bytes that all turns run through in quick units, against those in the region.
Added to the first are what a jump from unit to unit takes, more for one that looks an address up, and to the second what each turn that leaves a loop takes, and the end of a way without one. It has to be a sixteenth less. Whoever asks counts the refusals (`No::Slower`).

<a id="regions"></a>**What it gives is a region: one way through the code, the one that is taken most.** It is entered at one word like any unit, in the plan with the flags saved: at `entry` or, where the instruction there may have to leave in front of itself, at a later word of the way (`Unit.entries`), as the way out would lead to the gate again. So the quick version needs a unit that begins there. From there it follows the usual side of each branch, goes into the functions that are called and out of them again,
and over an indirect branch to its usual target, behind a comparison of the address (a guard). At a loop's head it closes. Where the path closes to no loop, **the region is a way without one**: from `entry` through the calls that it makes up to its own function's return, a second visit of the same branch backwards, 256 instructions, or the first word that the path or the optimizer doesn't know. There it goes out like at any way out. What is taken less often has a second way in the region, up to where it meets the first one again, or leaves it. So a region has:
- **Words of up to 8 pages.** `Unit.used`, `entries` and `Row.word` count them through these pages, 4,096 for each, wherever they are: word 4,096 is the first one of the second page. So a word has 16 bits there as in every unit, and `Image::new` takes the copies of the pages one after the other. The first page is the one that the region is entered in. What
  is counted in bytes, `Exit.target` and `Reloc::GuestPc`, is real, from the start of the first page. The image names each further page: its distance and its `PageDigest`, by which it is looked for. It is good only where all of them are at these distances
  and have the words it was made from, by one SHA-256 digest of these words of all its pages, as each unit has one of its own.
- **Every word that its code relies on is in `Unit.used`**, those behind its end too if they are why some flags are not made ([what a unit may rely on](#what-a-unit-may-rely-on)).
- **It is entered through its gate only**, which tests, with one jump, the marks of all runs that its pages belong to. No link goes straight to it, not from its own page or run either. None is looked at inside: whatever takes a mark for all has its `dsb` wait until no vCPU is in translated code that it has not asked, and one that is
  asked leaves its unit at the next row (section 9, rules 5 and 7).
- **These marks also say that its pages are the right ones in this space.** From the moment it is placed it is tied to the pages as the cache knows them, by number and life, and so to their frames, and never to "the page at that distance". Another program may have the first page's frame and another page behind it: its vCPUs have walked to
  that one, so they can't have the mark of the run that holds the region's second page, nor the one of a run that holds both.
- **Its shut gate leads to the quick unit's gate**, which asks for the first page alone, and not to the runtime: a program for which it never opens must not leave translated code each time. The runtime knows nothing of it: `find` and `follow` give the quick unit, and only links and the lookup tables' entries for its word lead to its gate. What a
  vCPU has lost by a TLBI it gets back from the quick unit, whose links to the other pages ask for them.
- **It is dropped, never put to sleep**, as soon as one of its pages is dropped, put to sleep, moved to another address or given another run, and comes again from the file. The cache lists it with each of its pages.
- **No stub is inside a region**, only at its ways out. So nothing that may call `quiet`, change the space or a system register, or do an access by hand, comes between two of its instructions; TLBI, ERET, SVC and MSR are not in it, but for the setting and clearing of DAIF, which asks nobody
  unless an interrupt waits, and leaves then. ISB and DSB are as in a quick unit (rule 7).
- **Rows as every unit has them, so exact state needs nothing new in the monitor.** A row belongs to one ARM instruction, and the rows are in the order in which the ARM CPU would do them on this way. At each place that can fault, or where an interrupt can end an instruction, the map says where every ARM register is. The optimizer writes registers and flags to the vCPU
  only where it runs out of registers or at a way out, so the map says how to work a value out that is nowhere (`RegisterMap::made`): `Sum { reg, add }`, what a host register has plus a number; `Added(by)`, the same of the register's own place in the vCPU; `Kept { word, add }` of one of the vCPU's scratch words; `Value(i64)`; and `Pc(i32)`, an address so
  many bytes from the first page. NZCV comes from the operands of a comparison (`FlagsAt::Of`), of one and up to two CCMPs behind it, each with its condition and its own flags (`Chain`), or is in its saved form where an operand would be (`Word`). An operand has a home like a register, or `Register { arm, add }`: what that ARM register has once all of them are
  worked out, plus a number. Whoever takes the registers from a stop does all this once (`Origin::region`), as with `Smallest` now. Where nobody reads NZCV any more before it is written, a row may say `Saved` and have something else there, as a quick unit's does.
- **An address may have a tag**, which ARM ignores and x86 does not: in a context with `Ctx::TBI`, at the words in `tagged`, the region takes it out, once for each value, and the register keeps its tag. At any other word a tag faults, the quick version does that instruction, and whoever counts these faults asks for the region again with the word in `tagged`.
- **An instruction that the optimizer has no form for is the quick unit's code** (vector instructions, floating point, atomics, division), with the general registers where the region has them and the vector registers in the plan, where they
  are all through a region. What that code would do by a stub is a way out in front of the instruction: the quick version does it. An instruction whose code always asks a stub, or has rows of its own, ends the way. Where that code works in the vCPU's scratch words (`Asm::scratch_words`), no value of the region
  waits in one of them meanwhile: those it writes are emptied before it, and the maker gives the region up if something is left in one.
- **No row of it is `enter`.** After a fault that is mended, an interrupt, or an instruction done by hand, the vCPU goes on in the quick version, at the word where it was, with the registers in the plan.
- **A way out is one like any unit's**: all registers where the plan has them, NZCV saved, and then an exit that is linked, or a lookup for a guard that failed. Where it leaves in the middle of a function that it has gone into, it pushes nothing: that function's return finds no pair that matches, leaves the stack as it is
  and looks the address up. So no address of another unit is in a region's code but in its links. For a guard's way out the image needs no more than that: links lead to the quick version, as no region is entered there.
- **All of rule 9.** Each load and store of the ARM code is done, in its order and size, and no store twice. What a load gives may be known before it is done, from a store of the same region to the same address or from a comparison: then the region goes on with that at once, does the load all the same and compares, and if they differ leaves in front of the instruction,
  which the quick version does anew. Of the two loads only the second one's number is ever used, and one of a device faults before it has read anything. So nothing waits for such a load, and a wrong guess costs time alone, whatever another CPU has stored or a second mapping of the page leads to.
- **It is held to the same tests**: the recordings, random programs against the quick version and against the reference, an interrupt at each host byte and a fault at each access, with the state compared there.

**What it gives is used as follows.**
- **Its words are compared as it is placed**, some seconds after the copies, in the order that rule 6 wants: take `Cache::now`; find every one of its pages at its distance, by the pages themselves; read their words and compare the SHA-256 digest; then `place_region`, which refuses if a frame of any of these pages was dropped since that `now`, or one of them sleeps. If anything differs, the region is thrown away. A `PageDigest` is no proof: it only says where to look.
- **Placing it takes no vCPU's mark.** The one that works is idle, may be in another program or in none, and hasn't walked to these pages. The region belongs to the pages, by their number and life; the frames are marked as holding code, as for any unit; and each vCPU comes to it by its own marks, at the gate.
- **It is entered where vCPUs come by a link or a lookup**, and that is where a quick unit begins. A vCPU that comes back from a call, or goes round a loop inside of a unit, jumps to the middle of one. So a sample says where the vCPU came into the unit, and that word is the one that better code
  is made for; and if it is better to enter in the middle, at the word behind a call or a loop's head, the page's units are to end there first (`Cache::split_at`, `Hints::splits`): a unit then leaves by an exit in front of that word, in a loop too, and one that begins there leaves by an exit where it would come to its own first word again.
  The units that went through the word go, from the file too, and vCPUs make others as they come. This is done only once the optimizer has said that a region from there pays.
- **The quick unit stays.** The optimized one is only for the usual way: at every way out of it, after a guard that fails, a fault or an interrupt, the vCPU goes on in the quick one. Links and table entries of its entry lead to it. If a word of any of its pages changes, it goes as every unit does.
- In the file its record is of a kind of its own, belongs to the page where it is entered and names the digests of the others. At an entry that both have it comes first, whatever the order in the file, and a quick one made later does not outdate it. `join` joins only units of one kind, and of their branches to one another
  it leaves those exits that go to a word where a second version is to be entered (`Exit::stays`), or the next start would go past it.

## 8. Monitor, VM and QEMU (`mmu`, `gic`, `abi`)

**Rings and permissions.** EL0 is ring 3, EL1 is ring 0, in one set of x86 tables per address space, both halves in it. ARM's four access forms are x86's U and W bits exactly.
Execute permission is checked when code is looked up: guest pages are never executable in the x86 tables.

With the ARM MMU on, **a page of the low half with AP[1] = 0** (the kernel's own, or execute-only for programs) is a supervisor page of the x86 tables, but **never in tables in which units do `LDTR`
and `STTR`**: ring 0 would reach it, and so a kernel copy from user memory could read what the program itself may not. So a vCPU's tables of one address space are open or closed:
- They start open. Such pages are mapped like any other, and `Private.low_end` is 0, by which every `LDTR` and `STTR` goes by hand. Firmware, and a kernel that runs in the low half, stay there.
- The first `LDTR` or `STTR` of the low half that is done by hand closes them, for as long as they exist: the monitor takes out what they have of the low half, if any such page is there, and
  `low_end` is 2^47 from then on. An EL1 access to such a page faults now, and the monitor does it through its own walk.
- `low_end` goes with the tables in use: the host sets it at every entry into units. The tables are this vCPU's alone, and it writes them outside of units, so nobody else is told.

**A step is a unit of one instruction**, in a context of its own (`single_step`), which a vCPU has only where MDSCR_EL1.SS counts: at EL0, and at EL1 with KDE set and PSTATE.D clear.
- The runtime sees to PSTATE.SS. If it is clear, `Exception::Stepped` comes before anything else. If it is set, the vCPU runs one unit, and the runtime clears it once the instruction is done: before an SVC or HVC is
  told of, as those are done then, and not at all if the instruction has another exception or is to be tried again.
- The vCPU comes back to the runtime behind each. So no exit of such a unit is linked, no lookup table leads to one, and the host does nothing by itself behind what leaves it (`Frame::ALONE`). None is kept in the file or made better.
- Others pay nothing for it: that MDSCR_EL1.SS is set stands in the word that has PSTATE, which `ERET` looks at for IL anyway. An exception leads to EL1 with PSTATE.D set, where steps are off, and leaves the bit in the
  context until `to_step` takes it away: only the runtime runs a vCPU whose context has it.

**Breakpoints and watchpoints in registers are for EL0 alone**, and a vCPU at EL0 has `points` in its context while some are on. Units of that context are made for it, so all others stay as they are. Its way out of
them is as in a step: by the runtime (`Frame::ALONE`), and nothing of them is kept in the file or made better.
- Registers are a vCPU's own, and units are everybody's. So units of that context end in front of each address where **any** vCPU has a breakpoint (`Cache::break_at`), and whoever adds one drops those that go on past it, and
  has the ones refused that are being made. A unit may begin there, but no link and no table leads to it. So each vCPU comes to its own runtime there, and stops if the breakpoint is its own.
- There are six and four, as Apple's CPUs have. x86's four debug registers are used for none of them, so no number is the one from which on they would be missed or slow.
- A debugger writes these registers at each change of thread. The cache hears only of an address that the vCPU's last ones didn't have.
- A page with a watched address is in none of the vCPU's own x86 tables (`Shadow::keep_apart`), for EL1 neither. So each access to it faults and is done by hand, and there EL0's is compared with the addresses, before anything is read
  or written. Other vCPUs have the page as always. It is said again each time that the vCPU comes to EL0, as the tables may be others by then.
- `ERET` pays nothing: the bit in PSTATE's word that says that there are steps says it for these too. An `ERET` that finds it goes by the runtime.

**PAN is SMAP**, and no part of `Ctx`: plain loads and stores are the same code either way.
- `Private.pan` is the truth and AC follows it, but for the stretches below. Every entry into EL1 code sets AC if the field is 0. It also does if the vCPU goes on **where it was**, in the same unit
  after a fault, an interrupt or a stub, and had AC set there (`Frame::OPEN`). Whoever goes on anywhere else, or has written a system register, starts from the field alone.
- An exception to EL1 saves the field into SPSR, then sets it and clears AC when SCTLR_EL1.SPAN is 0. ERET sets both from SPSR.
- `MSR PAN` is an inline `stac` or `clac` and one store to the field.
- **`LDTR` and `STTR` at EL1 have EL0's rights without a walk**: a page of the low half that closed tables have is one that EL0 may read, and AP[2] forbids a write to both levels or to none. So a unit
  does the access with AC set, once it has compared the address with `Private.low_end`, unsigned. An address from there on, and so any of the high half, goes to `Mem(0)`, by hand and with the rights of
  the instruction at `pc`.
- **AC stays set from one of them to the next**: `stac` and `clac` take some 40 cycles together, more than the 64 bytes that a round of a kernel's copy moves. A stretch goes over plain loads and
  stores, arithmetic and branches in the unit, also round a loop, and ends before anything else and at every way out: the field is loaded into `rcx`, and `clac` done unless it is 0 (`jrcxz`). Both ends
  have rows of their own. **PAN holds inside**: a plain access first tests that its address is in the high half, and is done by hand if not, where the host sees to PAN.
- **One test does for what follows it** in the stretch: an access by the same base, from the tested address up to 4 KiB on, as the hole between the halves is larger. The high half has no such hole behind
  it, so there the test fails in the last 4 KiB too. Code behind a test counts on it, so a vCPU whose access failed one goes on through a lookup.
- **A write of TTBR0_EL1 or TTBR1_EL1 may be noted and done later.** Linux writes three for one switch between programs, with an empty table in the middle, and each would cost a way out and
  a CR3. With PAN set, EL1 reaches no page of the low half that programs may reach too. So while the tables in use have no other there, no mapping of the high half is for one ASID
  alone, for code neither, and EL1 has found no code by the tables of the low half, the host sets `Private.may_switch`. Such a unit then stores the register and `Private.switched`, and goes on with the CPU's tables of before.
  **Whatever could reach the low half asks the host first**: `low_end` is 0 from the write on, so the next `LDTR` or `STTR` asks before it goes by hand, and so does `MSR PAN, #0`: if `switched` is set they call `Tables` and begin again. The short ways of `ERET` and of a fault have the host change the tables first;
  everything else is a fault or a stub. An `hvc` that a unit answers (section 5) asks nobody, no more than an `ISB` does: it reaches no memory. The host changes the tables as soon as `enter` is over, before it does anything else. In the high half nothing has to wait for that: what is mapped there stays until
  a TLBI anyway, and what is not is a fault. The unit writes the register first and `switched` right behind it, so that the host never sees to half of a write that an interrupt stopped.
- Units never write EFLAGS as a whole, so no `popf`: it would carry AC, IF and TF. `sahf` is fine.
- CR0.AM stays 0, as AC in ring 3 would otherwise mean alignment faults.

**Addresses.** Both halves are 47 bits. The ARM system may give its low half 48, as Linux does for its map of physical addresses while it starts: what is mapped from 2^47 up is done by hand. The monitor and all translated code live in one top-level slot (512 GiB) of the high half, chosen where the guest's kernel has none (on a wide machine in a fixed one of the low half), and
position-independent. A guest kernel with 48 bits gets a wide machine, where the VMM can make one, and is refused where not. One with 52 is refused.

**A wide machine** runs a kernel with 48 bits of address in each half. Nobody knows beforehand what a kernel will ask for, so a machine begins as any other and becomes a wide one by the call wider (below, at the calls), once. All it costs is its own: it has a register plan of its own (`Plan::wide`), with a number of its own, so its units and those of its translation files are nobody else's,
and without it units are what they are here, byte for byte. x86 has 48 bits for both halves together, so they lie on the same addresses, and a constant that is added to each ARM address leads there:

| | ARM's | what is added | x86's |
|---|---|---|---|
| EL0 | 0 to 2^48 | -2^47 | all there are |
| EL1 | -2^48 to 0 | 2^47 + `SHIFT` | from -2^47 + `SHIFT` on; the last `SHIFT` have none |

- **`SHIFT` is 1 TiB, or half of that in the second layout** (`state::wide::Layout`). Kernels of today begin their half with a map of all memory. Without it that would lie on the lowest addresses of programs, where many are linked. For the kernel's last `SHIFT` x86 has no address.
  Linux chooses the place of its own text by chance (KASLR). In the first layout 0xffffa980_00000000 to 0xffffa9ff_ffffffff has the same x86 addresses as the first pages of programs, two thirds up their half, and in the second 0xffffaa00_00000000 to 0xffffaa7f_ffffffff. No place is bad in both.
- **A machine begins with the first, and moves to the second at most once**, as soon as the kernel has a page where programs have their first pages or their last ones, the stack: by the call wider again, and never back. The monitor's log has the page's address. Units and translation files are the same for both: the constant is in a register, and the monitor's part has
  the same number in bits 40 to 47 of the kernel's addresses, 149. What depends on the layout is that register and the monitor's own page tables.
- **The kernel's last part of 512 GiB has the place of another**, but for its last 2 MiB. Linux writes its page tables through a window there, an entry for each 4 KiB of memory, before it has a map of all: by hand that took 0.86 s for each GiB. In the first layout nobody's
  accesses reach the part of x86's beside the monitor's, as they have the monitor's number (below). `Private.moved` is what leads there: the difference to the kernel's own addresses of that part. In the second layout no part is free, and it is 0: all accesses to the last part are done by hand.
  - Units don't know that by themselves, and those of other instructions are what they would be without it. An instruction that has met such an address is one of the `tagged` words (section 5). A unit of EL1 has it ask for the monitor's part as always, then compare its address, with the offset, and add `Private.moved` if it is one of these.
    So a unit is right in either layout. In a stretch it is done by hand.
  - `Layout::to_x86` gives the place to whoever fills the tables or empties the TLB, and `Layout::to_arm` takes a CR2 back: one in that part is of EL1's last part alone.
- **The constant is in `r10`** while units run. Each access of the ARM system's has it as its index, and one with an index register makes its address before, in a scratch register. The state, the return stack and the tables of the monitor are reached without it. Units never
  write it. Whoever enters units loads that of their level. `LEA` and all that computes with addresses keeps ARM's.
- **It says 48 bits of physical address**, in `ID_AA64MMFR0_EL1`, whatever `Boot.pa_bits` is: a kernel with room to spare moves its map of all memory by KASLR's seed, to addresses that x86 has for programs. The promise of a saved machine stays
  `Boot.pa_bits`, and no memory of the machine's may end above 192 GiB, or the monitor refuses it at the start, by name.
- **Faults**: CR2 less the constant is the ARM address, but for what is moved (above). An address that x86 doesn't have is `#GP`, and the runtime finds it as for any (section 6), by what has the constant added.
- **EL1 can reach nothing below 2^48 by a plain access**: with its constant such an address isn't one of x86's. So it faults and is done by hand, with the rights that ARM's tables and PAN give it. That is for a kernel with PAN off, and for all with the MMU off.
- **AC is 0 for EL1 whatever PAN says**, but in a stretch of `LDTR` and `STTR`. Without it a plain access of the kernel's would find a program's page at the same x86 address and not fault. `MSR PAN` stores its field and nothing else. A page of the high half that programs may reach too is done by hand for EL1.
- **Each of the 512 parts of 512 GiB belongs to one**: the monitor, the kernel as soon as it has a page there or in the part before, or else the program. Of the two that each program needs, for its first pages and its last ones, the kernel takes none by a page in the part before. What another has there is done by hand. A set of tables keeps ARM's two halves apart, and has a top table more, which the CPU uses and which leads to both.
- **In a stretch AC keeps nobody out**, so its tests ask whose a part is. `Private.parts` has a byte for each of the 512 parts of a half: `NOT_USERS` says that units must not do `LDTR` in that part of the low half, and `NOT_KERNELS` that no plain access may be done with AC set in
  that part of the high one. Both also where the next part is another's, as one test does for 4 KiB more. `LDTR` and `STTR` have EL0's constant, which a unit with one loads into `r9` as the stretch begins. That register is then not its own either.
- **The monitor's part lies on addresses that the ARM system may ask for**, and always on the same ones: `abi::WIDE_SLOT`, which is part 300 of the low half and part 298 of the high one, or 299 in the second layout. Linux puts nothing there by itself: in the low half
  programs and what they map lie far below it or far above, in the high one the map of all memory ends below it and the kernel's own image begins above. Nothing was there in 306 starts of the kernels of three distributions. What a program or a kernel maps there all the same is done by hand, and what it hasn't mapped there is ARM's fault.
- **Each access asks first whether its address is in the monitor's part**, as no fault would tell: ring 3 may reach some pages there, and ring 0 all of them. The ask is `rorx rax, address, 40` and `cmp al, number`, and by hand if they are equal. It compares bits 40 to 47,
  so the part beside the monitor's is done by hand too. In a stretch the tests of `Private.parts` say it already.
  - One ask for a base register does for all accesses from it in the same straight run of code, which nobody jumps into, while nothing but constants is added to it, less than 512 KiB together with those of all other bases. The monitor has nothing in the first and the last GiB of its part, and no instruction's own offset is over 1 MiB.
  - The assembler knows which host registers were asked about since the ARM instruction began. If one accesses memory of the ARM system by another register, the emitter throws the instruction's code away and has it done by hand, so a form that nobody thought of is slow, never wrong.
  - **A vCPU goes on in the middle of a unit only if an ask of any of its `x` registers and `sp` would let it pass**: what the unit has asked before, another way there hasn't. Otherwise a unit is made from there. Going on where a fault or an interrupt stopped it, with nothing changed since, needs no such look.

**Pages.** Leaf sizes: 16 KiB as four 4 KiB entries written together, a 2 MiB contiguous run or a 32 MiB block as 2 MiB pages.
Each vCPU has x86 tables of its own, a set for each address space (`Key`: the ASID and the low half's table) it ran lately, with one high half for all of its sets.
- **All pages of the high half are global in x86.** Those that ARM calls private go before another ASID is entered. Pages of the low half that ARM calls global are not global in x86: another
  set may hold them, and only the set in use is looked at when one goes.
- A process switch loads CR3; where the CPU has PCID it keeps entries, and the design needs none.
- What a set misses of the `TLBI`s while it is not in use it reads from their log when it is used again. If the log has moved on too far, it starts empty.
- **A `TLBI` by address for one ASID is for the other sets only where one of ARM's tables of the last level was written.** On an ARM CPU it takes global pages from every space, and macOS's libraries are global: as each program ends, a
  `TLBI` over gigabytes names them all, and nothing of them has changed. So a vCPU knows for each 32 MiB of the low half where it has global pages which one table they come from, and the words of its 4 KiB pages as they were before the
  first entry was read (see "Only what was written"). While all vCPUs keep a page and its word is still that one, the others don't hear of the `TLBI`. It is for all as before where two tables have been for the same 32 MiB, where a table is
  not in 16 KiB pages, or beyond 512 times 32 MiB. The words are read behind the `TLBI`, and anew before the others are told.
  macOS writes to these tables all the time, mostly to entries that nobody has yet. So a vCPU also keeps each entry that it has given to some set, and where a word has changed the others hear only of pages whose entry is another one
  now: what ARM's tables still say, an ARM CPU may walk to again right behind the `TLBI`.
  This is about entries of the last level. One from a level above goes for the ASID that is named alone, on an ARM CPU too (Arm's page of the register `TLBI VAE1IS`). So a kernel that takes a table from several programs owes a `TLBI`
  for each of their ASIDs, or one for all, and each set hears of its own. A `TLBI`'s hint of the level is not looked at: all levels go.
- **A `TLBI` for one vCPU** drops what ARM's tables no longer say, and leaves the rest: an ARM CPU may walk them again right behind it. The set in use is compared at once, the others when they are used
  again. macOS does one over the whole shared region at most switches between programs, and as a rule nothing has changed.
- **Only what was written is compared again.** One of ARM's tables of the last level that was found unchanged a few times is read-only in every vCPU's x86 tables, although ARM lets it be written. The first store there faults:
  the vCPU adds to the word of that 4 KiB, which all share, and may write from then on until its own next `TLBI` of all, or until it changes sets or sleeps, if the tables of libraries are waiting for it. A page that is written again each time may be written for longer: for 32 of its `TLBI`s of all, then 64, and so on. Each x86 table remembers which of ARM's it was compared with, and that word: while both are the
  same nothing of it is read. **So whatever of the monitor's writes to the ARM system's memory by hand says so first**: `Shadow::writes`, inside `by_hand_with`. **What a device or the VMM writes is not seen.** A table that is in use is written by
  a CPU alone; what was written before it came into use is no matter. Of ARM's tables above the last level
  the kernel's are read-only in the same way, and a program's are walked each time.

```rust
pub trait Tables { fn read(&self, pa: u64) -> Option<u64>; }                     // ARM page-table words
pub fn walk<T: Tables>(t: &T, r: &Regime, va: u64, user: bool) -> Result<Leaf, Fault>;    // `Leaf::check` says whether an access is allowed
impl Walker<'_, T> { pub fn walk(&mut self, va: u64, user: bool) -> Result<Leaf, Fault>; }    // the same for many addresses in order, with one read each
pub trait Hardware: Tables { /* words that all vCPUs see, a full barrier, this vCPU's TLB and CR3, an interrupt for another vCPU */ }
impl Shadow {                                                                    // one vCPU's tables, for that vCPU alone
    pub fn enter(&mut self, h: &H, r: &Regime, key: Key) -> Result<(), Failed>;  // use the tables of an address space
    pub fn fill(&mut self, h: &H, r: &Regime, va: u64, a: Access, user: bool, pan: bool) -> Result<Filled, Failed>;    // after a fault: mapped, to be done by hand, or ARM's fault
    pub fn by_hand<T>(&mut self, h: &H, access: impl FnOnce(&H) -> T) -> T;      // an access by a walk of its own, which a `dsb` waits for
    pub fn by_hand_with<T>(&mut self, h: &H, access: impl FnOnce(&mut Shadow, &H) -> T) -> T;    // the same for one that may write, which calls
    pub fn writes(&mut self, h: &H, pa: u64);                                    // before it does
    pub fn look<T>(&mut self, h: &H, look: impl FnMut(&H) -> T) -> T;            // what a walk finds, for no access: no `dsb` waits for it, and it may run again
    pub fn has_device(&self, va: u64) -> bool;                                   // whether `fill` has lately found a device's page there, and
    pub fn device(&self, h: &H, r: &Regime, va: u64, (write, user, pan): (bool, bool, bool)) -> Option<&Leaf>;    // in `by_hand_with`: it, if all that the walk read is still so. It must be all that is accessed there
    pub fn low_end(&self) -> u64;                                                // for `Private.low_end`
    pub fn close(&mut self, h: &H);                                              // units do `LDTR` and `STTR` here from now on
    pub fn invalidate(&mut self, h: &H, op: Op);                                 // a TLBI for all vCPUs, finished by
    pub fn finish(&mut self, h: &H, others: u64);                                // the `dsb`, which asks `others` too; `unfinished` says whether one has something to wait for
    pub fn finish_alone(&mut self, h: &H) -> bool;                               // the same if nobody has to be waited for: whether it is done
    pub fn invalidate_here(&mut self, h: &H, r: &Regime, op: Op);                // a TLBI for this vCPU, done at once
    pub fn drop_all(&mut self, h: &H);                                           // TCR, MAIR or SCTLR changed
    pub fn answer(&mut self, h: &H);                                             // what another vCPU's request asks for; right at any other time too
    pub fn sleep(&mut self, h: &H); pub fn wake(&mut self, h: &H);               // in between nobody waits for this vCPU
}
pub fn tlbi(crm: u16, op2: u16, value: u64, r: &Regime) -> Option<(Op, bool)>;   // what a TLBI drops, and whether on all vCPUs
```

**`abi`.** `crates/abi/src/lib.rs` is the reference: the machine's memory layout, the state each vCPU starts in, `Boot`, `Shared`, and the calls. In short:
- The monitor is a flat file. The VMM puts it, its heap, the code cache, `Boot` and `Shared` below 4 GiB, and starts all vCPUs at once in 64-bit mode, on page tables that map everything at its own address.
- **Where the kernel's translated code begins stands in the image's header**: `ImageHeader.own_cpus` has from bit 16 (`KERNELS_CODE`) on how many MiB before the end of `Boot.cache` that is, as the VMM gave it, rounded down to
  2 MiB. The code fills some 40 MiB from there up. No other code runs as much, so where a host has few large pages a VMM takes some for it before the guest has its memory. It is a hint that nothing else rests on: a wrong one
  costs these pages. It doesn't hold where the memory for code is less than eight times as long, as the kernel's part is smaller then, and a VMM leaves it. 0: the monitor is older and doesn't say.
- **Where the heap ends and translated code begins, the monitor decides** as it starts, if the VMM put one right behind the other. It writes `Boot.heap` and `Boot.cache` anew then, `cache.at` last, so a VMM
  can tell the memory of translated code from the rest while the machine runs. The VMM's own two lengths count for their sum alone, and a VMM that doesn't look there loses nothing.
- **ARM physical addresses below 4 GiB are placed elsewhere** (`Boot::guest_physical`), since the x86 APIC pages would fall into the ARM machine's PCI window.
- **Device access: the monitor does one plain `mov` of 1 to 8 bytes at the device's guest-physical address**, which leaves the VM as an ordinary MMIO exit. Doorbells with an `ioeventfd` then work
  as they do for x86-64 guests. What the guest maps as ARM device memory always goes this way; what it maps as normal memory is mapped, whatever is behind it.
  **A plain load or store of one register, to a page that this vCPU has met, never gets to the runtime**: the monitor's vector for the fault reads the entries of the last walk again, does the access and goes on
  at the next row, if the registers but the loaded one are where they were. Any other access, and one to the interrupt controller or the AES engine whose answer may be an interrupt, is an access by hand (section 6).
- The GIC, the timers and PSCI are in the monitor. The VMM only moves SPI lines: `level`, then `raised` for a rise, then an interrupt on one vCPU. So a pulse is not lost.
  **Each bit it sets in `raised` is an edge, also of a line that is high already**: devices that share an SPI needn't wait for each other. A message-signalled interrupt has no level, so the VMM may note it in `raised` alone.
  A fall is told in the same way, or the guest takes an interrupt again and again that is over. It needs no interrupt of its own while `raised` still has a bit in that word, as the monitor then has yet to look.
- **`Boot.cpu_numbers` says by which numbers the ARM system knows its vCPUs**, in `MPIDR_EL1`, `CPU_ON`, `GICR_TYPER`, routes and SGIs: the same as the description that the VMM gives it. `CPUS_BY_16`, which is 0 and so what every VMM from before says: affinity 0 has 16
  values, and affinity 1 goes on, so vCPU 16 is 0x100. `CPUS_IN_A_ROW`: affinity 0 has them all, so vCPU 16 is 0x10, and an SGI reaches it by the range selector, which `GICD_TYPER.RSS` and `ICC_CTLR_EL1.RSS` then offer. With up to 16 vCPUs the two are one
  machine. macOS wants the second: its own description of a virtual Mac has up to 32 CPUs so, and as one of them comes up its kernel looks at the lowest 8 bits of `MPIDR_EL1` alone. The monitor refuses any other value at its start, by name.
  **A monitor from before doesn't look at the field**: it numbers by 16 and says nothing. So a VMM that wants the second for more than 16 vCPUs first looks for `NUMBERS_CPUS` in `ImageHeader.own_cpus`, and refuses the start itself without it.
- **`Boot.midr` is what `MIDR_EL1` reads**, so whose CPU the ARM system takes this for. 0, as every VMM from before leaves it, is the monitor's own number, whose maker is nobody: Linux chooses workarounds for faults of particular chips by it, and there are none
  to work around. A VMM names to macOS what Apple's own virtual machines have, `0x610f0000`: Apple as the maker, and no model. It is a name and changes nothing else: what the CPU can do stays in the feature registers. A machine that goes on from a saved state reads the
  number that it was shown, until the ARM system resets it. A monitor without `NAMES_CPU` in `ImageHeader.own_cpus` shows its own number, which harms nobody.
- **The AES engine of a machine for macOS is in the monitor too** (`aes`), where `Boot.engine` names one and its keys. The monitor clears the
  keys there before the first ARM instruction, and says none in its log. It moves the engine's line in `level` and `raised` itself, by atomic
  changes of that one bit, as the VMM has to do with all others. At the first thing that `aes` doesn't know it lowers the line, writes to the VMM's engine what that has to know
  (key, beginning, last flag, mask, the words of an unfinished command), and leaves the engine to it until the next reset. So the VMM has a whole
  engine, which stays as a reset leaves it, with its line down, if nobody gets to it.
- **What a command of that engine does to memory** the vCPU does behind the access that ends the command, outside of `by_hand_with`, as others may wait for that.
  If another vCPU gets to the engine before, that one does it first, under the engine's lock.
- <a id="hyper-v"></a>**One call of Hyper-V's**: KVM has it beside its own, and the monitor uses it to have a vCPU [thrown out of the guest](#thrown-out). KVM takes it only from a vCPU whose CPUID has Hyper-V's leaves, and they are where KVM's own are otherwise. So the VMM gives 0x40000001 with EAX "Hv#1" and 0x40000004 with EAX bit 2 (empty other vCPUs' TLBs by a call), and KVM's two leaves at 0x40000100 and 0x40000101. It does so if `KVM_CAP_HYPERV_TLBFLUSH` is there and the host has Linux 5.17 or later: the call waits for whoever it throws out only since then. And only for a monitor whose `ImageHeader.own_cpus` has the bit `FINDS_KVM`, as an older one looks for KVM's leaves at the first place alone. Without the leaves the monitor does without the call. It says that it is a guest of Hyper-V (MSR 0x40000000) for the moment of the call alone: as long as it says so, KVM takes every call of every vCPU for one of Hyper-V's.
- <a id="own-vcpu"></a>**A vCPU of the monitor's own**: `Boot.own_cpus` is 1 if there is one, and 0 otherwise. The VMM makes one only for a monitor whose `ImageHeader.own_cpus` says 1, and a VMM that knows of none leaves both alone and 0, so the version is the same with it and without. Its number is `Boot.cpus`, which stays the number of the ARM machine's, and it is what its local APIC and `rsi` say. It starts with the others, by the same first instruction, tables and registers.
  - It never runs ARM code, so the ARM machine must not see it: not in the device tree, PSCI, the GIC or the list of CPUs that a debugger is shown. No device's interrupt goes to it, and `Shared.irq_cpu` never names it. It makes the calls log, crash and parked, reads the guest's memory and never writes there, and never reaches a device.
  - **The VMM treats it as one of the ARM machine's vCPUs in all that has to do with their running**: it gets the interrupt for `park` and for `plain`, and is parked only once it has made the call; it is out of the guest when the VM's memory slots change; a reset takes it out and starts it anew. Its `Registers` have nothing but `parked`. Nothing of it is in a saved state: what it had half done is lost, as at a reset.
  - The VMM makes one only if the process may use at least one hardware thread more than the ARM machine has vCPUs. Its thread has the same priority as theirs, as they may wait for a lock that it holds. It sleeps by `hlt`, without a timer, when there is nothing to do.
  - **The monitor works without one**, and with one that never comes: the guest's vCPUs then lend it time, and rest a little less.
- **A vCPU that hangs can be seen from outside**: at `Shared.alive_at` each vCPU has a number, the monitor's own one too, and adds 1 to it whenever it takes an interrupt. The places where the monitor lets
  interrupts in for a moment on purpose count by that. Not each time they come on, as that would be on the way into translated code. The number may stand still while interrupts are on; it moves whenever one is taken.
  - The VMM looks each second. Where a number has stood still for some seconds in which that vCPU's thread used its CPU nearly all the time, it takes the vCPU out of the guest for a moment, a few times one after the other, and writes `rip`, `rsp` and the
    flags to its log. With interrupts on in the first look nothing is wrong. All vCPUs that stand still go into one report: once one hangs, the others soon wait for its answer to a `dsb` with their interrupts off too, and it is the odd one among them.
    One that doesn't come out of the guest hangs in the host, and the VMM says that.
  - `rip` says nothing without the monitor's file and where it lies. So the monitor's first line in the log has its base address, and the VMM says which file it loaded.
  - A monitor without these numbers leaves 0 there, and a VMM that knows of none doesn't look: the version is the same.
- The guest's memory is one span, `Boot.ram`, and from version 3 on a second one for firmware that has memory of its own, `Boot.firmware`. Only there does the monitor fetch code and read page
  tables, and with the MMU off all else counts as devices.
- Before the VMM makes a vCPU it asks KVM not to end `mwait` in the guest, if KVM offers that (`KVM_CAP_X86_DISABLE_EXITS`, bit 0 alone). A vCPU without work first watches a word for some microseconds, on AMD's CPUs by
  `mwaitx`, which KVM otherwise ends at once, with an exit each time. `Boot.mwait_leaves` says that KVM still does; the monitor then watches the word in a loop, and its log says which it is. 0 means that it waits, or that nobody said: a package always has a monitor and a VMM that know of the same words. `hlt` (bit 1) goes on leaving the guest: a vCPU that sleeps is to have no CPU.
- <a id="timer"></a>**The timer of a vCPU** is that of its local APIC, set to the time-stamp counter's value at which it is to come (`IA32_TSC_DEADLINE`). KVM has that on every CPU. The Windows Hypervisor Platform has it only where the CPU does, so not on AMD's: bit 24 of ECX in
  leaf 1 of CPUID is 0 there. The monitor then has the timer count down once, by `Boot.apic_hz`, the rate at which it counts undivided, which the platform tells. It looks at that bit once, at its start. The timer counts 32 bits, 21 s at the 200 MHz that Windows has: for a later time it comes earlier,
  and the vCPU goes by the clock and sets it again. 0 in `Boot.apic_hz` means that the VMM doesn't know, and the monitor ends at its start if the CPU lacks the timer. `ImageHeader.own_cpus` has the bit `COUNTS` if the monitor can do without it.
- **Memory that a device has**, version 4: a screen's is a slot of the VM like the RAM, only that its place is up to the guest, which may move it. `Shared.plain` says where such memory is, and ARM code reaches it by
  the x86 tables then. ARM's tables call it a device's, so without that each access is a fault and done by hand: macOS clears a screen with 4 million stores of 4 bytes, at 1 µs each. x86's plain memory keeps
  what ARM promises for a device's, with two exceptions. An access need not happen once, by itself and as wide as it was, which memory does not notice. And ARM keeps all accesses to a device in the program's
  order, while x86 lets a load go before an earlier store elsewhere: two vCPUs that signal to each other through such memory alone could see that. We accept it, as nobody uses a screen like that. The VMM changes the table while it holds all vCPUs, counts `Shared.plain_changes` up and leaves
  each an interrupt. So whoever still has the old place mapped gives that up before it runs ARM code again: none runs while the VMM writes, units run with interrupts on, and one that sleeps in `hlt` wakes by it.
  **What ARM forbids of a device's memory works there**: an unaligned access and `DC ZVA` are no faults, and exclusives are those of memory. We accept that, so only memory that the VMM itself has for a device is given, as for a screen, and never that of a real device behind it.
- `out` to port 0x5e00 asks the VMM: off, reset, crash, log, parked, ready, save, no state, refused, read, fits, and wider.
- **What an ARM system asks for and this machine doesn't have** ends the machine by the call refused, with one sentence in the log, a line that begins with `monitor: this kernel`: its page tables are big-endian, for one. Other vCPUs may write lines behind it. It is no crash, so the VMM shows that sentence and no registers.
- **No vCPU ever touches memory that a file stands behind, to read or to write.** The host takes the pages of a file back when its memory runs short, and then the touch waits for the disk, the whole vCPU with it: a macOS start has had its vCPUs
  asleep for 15 to 85 % of the time that way. A write may sleep too: while the page is on its way to the disk, or because too much waits to be written. So no file is mapped into the virtual machine: not the
  translation file, and none that the VMM may add. What is in a file comes and goes through anonymous memory, and what needs a disk is for threads of the VMM that no vCPU waits for. The guest's own memory and the monitor's are anonymous too.
- **The translation file** (section 7), version 8: a sparse file whose length never changes while the machine runs, `Boot.store_len`, 0 where there is none. It is no memory of the virtual machine. Where nothing was written it reads as zeros.
  - **Writing.** The monitor asks with a list of up to 64 `Item`s: write these bytes there, give this range back to the disk, or have the host read this one into its own memory, as it will be wanted in the next seconds. It puts the list's place and length in `Shared`, counts `given` up and calls save. The VMM does the
    items in order on a thread of its own, writes to each whether it is done, and counts `saved` up. Offsets and lengths are multiples of 4096. Neither the list nor the bytes change before that.
  - **Reading.** The monitor writes `Item`s to some of 64 places in its own memory (`reads_at`), each of which says which bytes of the file go where in its memory, and makes the call read, which names the places. The thread that runs the vCPU asks the host whether it has those bytes in its memory
    and not on their way there, copies them, writes `done` to each, and the vCPU goes on: 10 microseconds for a page's records, and 15 for one in a hundred, on a host whose CPUs are all taken. A thread that is woken for this gets a CPU late there: answers then took 0.3 to 0.9 ms.
    The vCPU hears nothing until then, so **that thread waits for nobody**: neither for a lock, whose holder may have lost its CPU, nor for a call to the host that waits for others. It tries once, and else the answer is 3, below.
    On Linux most calls do wait, on a file whose pages are all in memory as well: `mincore` for the lock of the process's address space, behind whoever is to change a mapping and whatever that one waits for (up to 0.38 s, all vCPUs at once, after a
    saved machine went on), any read for the file system's journal, to write the time of access (1.03 s for a plain one on ext4, 63 ms with `RWF_NOWAIT` on btrfs, none with `O_NOATIME`), and `RWF_NOWAIT` for memory, as it begins to read ahead what isn't there (20 ms).
    So the VMM has the file open with `O_NOATIME` and asks `cachestat` (Linux 6.5), which takes no such lock. That counts the pages that are still on their way as well, and a plain read waits for those. With `RWF_NOWAIT` the read says so instead, and never took 5 ms, in 775,000 reads beside the same loads.
    Some file systems refuse it, bcachefs, NFS and tmpfs among them. There the VMM counts by itself, for each 128 KiB of the file, what it has asked of the disk: up before it asks, and down when a thread that no vCPU waits for has seen by `mincore` that all of it came. While a count isn't 0, what lies there is late.
    A file system may bring in more than it was asked for: bcachefs reads whole extents, and a vCPU stood for 0.35 s at a page behind the end. So for as long as the ask itself takes the VMM counts 2 MiB behind it as well, and then what of that is on its way.
    Only a kernel that hasn't got `cachestat`, or a container whose filter forbids it, leaves `mincore` to the vCPU's thread. `run-vm` does all of this in `in_memory.rs`.
    So **nobody but the vCPU's own thread, during a call, writes what was read into the monitor's memory**, and a reset has no reads to wait for.
  - **What the host doesn't have in its memory** gets a `done` of 3, and the vCPU goes on. A thread of the VMM's reads just that range into memory of its own, and the next read of the same range takes it from there. So it comes even where the host keeps no pages of the file, or doesn't tell which. 128 of them are on their way at once at most.
    **It stays there for a while when it has been taken**, unless the host has it in its memory by then. One part of the file may be several items, as the monitor's memory for it may lie in several places, and the monitor asks for all of them again until all are there at once. If each went as it was taken, two that didn't come at the same time would miss each other every time.
    `run-vm` keeps 16 MiB of what came, and lets go of what was taken first.
    What a list writes makes what was read of that place before void. If the host takes a page back between the question and the copy, the vCPU waits for that one read; nothing on Linux prevents that where the file system has no `RWF_NOWAIT`.
  - **The call save needs nothing of the vCPU**, so the VMM has KVM take its number and wake a thread (`KVM_IOEVENTFD` with a value of 4 bytes), and the vCPU is back in the guest without a lock of the VMM's.
  - **Only the start waits**: before the first ARM instruction the monitor reads the file's heads, the filter and the newest indexes in the same way, the heads as the first thing that it does, on the VMM's own page tables. So the VMM's threads run before the vCPUs do.
  - **The VMM trusts no item.** One outside of the file, or whose memory is outside of the monitor's heap and code cache, is not done and is logged. A list or places that lie elsewhere, or are too many, end the machine, as the monitor's own state is wrong then.
  - A full disk leaves a write undone, and the VM runs on; what the file has there may be anything then, which the sums find. If it fails to read something, that item's `done` is 2, and the others are done as ever. A write that the
    host puts off may fail later, unseen, and after a power cut any part of what was written last may be missing, whichever was first: that is for the sums as well. A clean exit finishes the list in hand, if that takes a few seconds at most, and leaves the rest to the host. So does a reset, after which the file is as it was left.
  - **The file's length** is its limit, or what it is already, if that is more: a VMM never cuts it. If the user names no limit, it is 64 GiB, or a tenth of what the host's disk has free if that is less. A disk whose file system has no
    sparse files (the file takes room as soon as it has its length) gets none. The VMM locks the file, and a second machine goes without.
  - The monitor uses 64 GiB of it at most.
- **The registers for a debugger**, version 3: ARM's own view of them, `Registers`, is in the monitor's memory at `Shared.registers_at`, one after the other. The monitor's `Vcpu` is no part of the
  contract. To look, once `registers_at` is there, the VMM sets `Shared.park` to a number, each time one more than the last, and sends every vCPU the interrupt. Each stops between two ARM instructions, writes its `Registers` with that number in `parked`, and calls parked, which returns once
  `park` is another. A vCPU that sleeps does so too, and one that is switched off, which says just that. Before the call it lets go of the page tables and the code cache, so a vCPU that waits for
  others in a `dsb` gets on and can stop as well. What the VMM writes there changes nothing.
  **Each park has a new number**, and the VMM lets a vCPU that has called with it go on only once `park` is 0 or another number. One that comes back while `park` is still the same calls once more, without any ARM code in between.
- **Saving a machine and going on with it**, version 6. [plan.md](plan.md), section 2.5, says what is saved and why. The state is one piece of bytes that the VMM keeps and doesn't look into. Their form is
  the monitor's own, with a number, and the crate `suspend` has it. They are all that the VMM hasn't got itself.
  - **All vCPUs are parked when each has made the call with this park's number in its `Registers.parked`.** One that is late for the last park shows the last number: it doesn't count, and calls again. The VMM may make `park` 0
    while only some have called, when it doesn't want to wait any longer, and may park anew at once.
  - `Shared.state_at` and `state_len`: where the monitor has the state, whole from the moment when all are parked and until `park` is 0 again. It is written at every park, also one for a debugger. It has `STATE_LEN` bytes at the most, whatever machine it is.
    `Boot.state`: the bytes to go on with, in whole pages of the monitor's own memory below `LOW_END`, apart from the other spans, or a length of 0.
  - **A vCPU that sleeps in an instruction is behind it**, in the state and for a debugger: after `wfi`, or after the `hvc` that waits. ARM and PSCI allow each such sleep to end at any time. The vCPU itself stays where it is, as the machine may go on here.
  - **To save, in this order.** (1) `park` and the interrupts for all vCPUs, until all are parked. (2) The devices come to rest: reads and writes of disks that are on their way are finished. What they do to
    lines goes to `level` and `raised` as ever, and nobody takes it. (3) RAM, firmware, the devices, then `level` and `raised` as whole words, the numbers in `Boot`, and the state's bytes, by the VMM. (4) The end, or `park` back to 0, and
    the machine goes on as if nothing had been. The devices come before the memory, as they write into it, and behind the vCPUs, as those ask them for more.
  - **To go on.** A new machine with the same numbers. The VMM puts back memory and devices, and behind them `level` and `raised`, as some devices set their lines while they are loaded. The rest of `Shared` is as for a first start, `plain` too, which may
    change until the first ARM instruction, and `Boot` with it but for `Boot.state`. Then all vCPUs start at the monitor's first instruction. The monitor begins with the lines as the saved words have them, and
    then takes over `level` and `raised`. So a line that went down while all were parked is seen to have done so.
  - **The monitor takes `level` and `raised` over once before the first ARM instruction, with its interrupts on, at every start.** So a bit that stands in `raised` by then needs no interrupt.
  - **The VMM marks the state as used before it starts the vCPUs**, and takes none that is marked, or whose disk has changed since. From the first ARM instruction on, the disk is no longer the one that this memory knows. A change is told by each file's length and time, so a machine with a disk that has no such time isn't saved. The mark has to
    outlast a power cut: a file's time that a write changes may not, though its data do. The same holds when the old machine goes on behind a save. Whether a state is whole the VMM says by an end of its own, as a file that was cut short may read as zeros.
  - **What makes it another machine:** its vCPUs and SPIs by number, the last vCPU's number in `MPIDR_EL1` and so how they are numbered, `ram`, `firmware`, `gicd`, `gicr`, `counter_hz`, `pa_bits`, and the place and interrupt of the engine have to be as they were. The CPU doesn't: the state has the guest's identity registers with it, and the monitor shows those again, not its own.
    It refuses the state if one of their fields promises what it, or this host's CPU, can't do. By Arm's rule for these registers a higher value has all that a lower one has; a field for which that isn't so has to be equal.
    So a newer monitor or CPU goes on with an old state, and one that has lost a feature doesn't.
  - **A machine becomes a wide one in the same way.** `Boot.wide` is `MAY_WIDEN` where the VMM knows this, and `WIDE` in a wide machine, or `WIDE_SECOND` in its second layout. A vCPU whose kernel turns on 48 bits of its own addresses, in a machine that may widen, makes the call wider and waits
    for a park as one that sleeps does, behind the instruction that asked. The VMM parks all, as to save, and leaves RAM, devices, the translation file and what `level` and `raised` say where they are. Only the monitor's own memory is made anew, for a start with
    the state and `WIDE`. If it is being saved just then, that comes first: the state is a good one, and the vCPU doesn't call again, so the VMM remembers that it was asked. The state doesn't say whether its machine was wide: one of a wide machine that is given to a monitor with `MAY_WIDEN` makes the call at once. A reset begins with `MAY_WIDEN`.
    In a machine with `WIDE` any vCPU may make the call once more, at any time, and the VMM does the same with `WIDE_SECOND`. That vCPU doesn't wait: it goes on until it is parked, as all do. With `WIDE_SECOND` nobody calls.
  - The bytes' form has a number. A monitor with a new one reads the one before it too, and refuses all others by their number.
  - **If the bytes are not for this machine**, the monitor makes the call no state, before anything of the guest's has changed, with the reason in its log. The VMM may then start anew.
  - **To look before anything is given up.** A state that doesn't fit is to be refused while it is loaded, before the VMM marks it as used and before anything on a disk has changed. So the VMM starts the vCPUs once with `Boot.looks_only` not 0,
    `Boot.state` as it is to be and `store_len` 0: without the translation file, which this may not change. The monitor does all that it does before a start, puts the state in place, and then makes the call fits instead of letting a vCPU go on. Or it makes
    the call no state, with the reason as the last line of its log. The RAM may still be missing: it reads none of it, and writes none. For the start behind it the VMM sets everything up as after a reset. It asks only a monitor whose
    `ImageHeader.own_cpus` has the bit `LOOKS`, as an older one would start the machine. The monitor's own vCPU isn't needed for it: `own_cpus` may be 0.
  - **The AES engine's keys are never in the state.** They come in `Boot.engine` again.
  - The monitor copies a state before it checks it, and uses nothing but the copy. It comes from the user's own disk, but a wrong one must not take the monitor along: each register is written as the ARM system would write it, and has to read
    as it was, or the state is refused. So nothing is dropped without a word, and no state can have what ARM code could not have made.
  - The first access to a page of the RAM may take milliseconds, also under a lock of the monitor's, if the VMM brings the memory in as it is asked for.
- **The guest's identity registers are the monitor's own**, as only the translator knows what it can do. The VMM gives the address width.
  Not telling a feature any more ends no saved session as long as the instructions are there; taking the instructions away does.

**QEMU side.** A new accelerator for `qemu-system-aarch64` on x86-64 hosts, as HVF is one on Macs: the `vmapple` machine, its devices and the ARM CPU object stay; the accelerator's
CPU thread runs an x86 vCPU instead. It owns the KVM (later Hyper-V) calls, the memory slots, a GIC class that writes `level` and `raised`, and the copy of `Registers` into QEMU's ARM state.

## 9. Rules that keep it correct

1. **Exact state.** At every host instruction that can fault, all ARM registers hold their values from before the ARM instruction, in the places the side table names. So inside one ARM
   instruction: first all memory accesses, then destination, write-back and flags. A fault means "not executed"; of a faulting store pair, one half may have been written, as ARM allows.
   Of a faulting load of two registers, either may have changed that its address isn't made of. An Apple CPU may well leave them alone, but nothing we know of reads them then: the load is
   done again, for which the address's registers stay as they were, or the program is told of the fault, and what the load was to overwrite is of no use to it.
2. **Interrupts** may arrive at any host byte. `Row.commit` is the first host byte after which the instruction must not be started again: behind its first store, atomic or register
   change. Before it: the state is the instruction's start. After it: single-step to the next row. A fused group counts as one instruction.
   The jump to a stub that is not called is past it too: the call in front of it has left a word on the return stack that only the stub takes off. `Unit::check` refuses a unit that has it otherwise.
   A row whose `commit` is 0 has no such byte at all: its first one is already past the start, so an interrupt is never taken there, and the steps go on to the next row.
   A step goes through `Frame`, which has neither `k1` nor the upper halves of `ymm`: from `commit` on, nothing that is still needed is in one of them, unless it is zero.
   **The upper halves of the vector registers are zero after every way into a unit that loads the registers from `Frame`**, as every such load has a VEX or EVEX prefix, which clears them: the monitor's `go` and `run-user`'s `enter`.
   A way back that loads none leaves them as they were: an interrupt that the monitor answers in its vector, and a signal after which the kernel goes on. A single step comes back by one or the other. So a register of 32 zero bytes that a store of
   the same ARM instruction read is good for the next one, wherever control was in between.
   After a fault that the runtime had mended, the row starts again from its first byte unless `commit` is past, for the same reason.
3. **A translation belongs to physical bytes and to an address, and each vCPU finds it by itself.** The code of a page is one for all programs that have the frame at the address, and for all vCPUs. **A vCPU runs it only after a walk of
   its own, by the tables of the space that it is in, with execute permission, under rule 6**, and until a TLBI that is for that walk. The mark of the page's run says that this is so (section 7), and nothing else does: not that the unit is in a lookup table, or linked, or was found by another.
   So lookup tables and links hold gates, which test the mark, and `Cache::follow` asks for it. The runtime uses the table as translated code does (`Cache::look_up`), and walks only for what is not there or shut. The return stack is the third way in, and asks for nothing: rule 5 says when it is emptied.
4. **Links** join two units of one context, whatever programs have them. **A link to a page of another run goes to the unit's gate. Inside a run it is straight**, once every vCPU has been quiet since either page came there: before that somebody may be in the run who has not found the page, or in the page who has not found the run.
   A TLBI leaves all links as they are. Whoever drops a unit, or puts its page to sleep, cuts every link into it, takes it out of the lookup table, and out of what `follow` finds, before the moment that it waits for. A page that goes to another run while it is awake keeps all ways that lead to a gate.
   Only links inside a page that goes to sleep stay, as its units come back together. Those that lead out of it are cut too: it may wake in another run.
   **A page comes to a run before the first way leads to its units, and leaves it after the last one is gone.** A vCPU gets a run's mark for the pages that are in it then, between any two steps of whoever has the cache's lock. If a page
   left first, one that has another page there would get the mark, and a link that is still to be cut would lead it into code that it does not have. So `Cache::join` puts the page into the run, takes the marks of the others, and only then says of
   the units which run they are of. A page that falls asleep or is cut has its regions, table entries and links cut before it is taken out (`Inner::leave`). One that goes to another run has its regions cut and the straight links to it and from it go to gates, and only then do its gates ask for that run and its units say that they are of it: whoever has found the pages there may have its mark before. All that is while it is of both runs and the old one gives nobody its mark without a look at it (`Cache::part_on`). For making room and for units that give way it is the same `cut`.
   Tests, and monitors with `checks`, look at this each time a page leaves.
   Other vCPUs may be running a link while it is written, so only its aligned 4-byte displacement ever changes, in one store, to a unit or a gate or back to the stub. The same is so for the mark that a gate asks for.
5. **No memory of a dropped unit is reused** until every vCPU has called `quiet` since. The drop asks the others by an interrupt. A vCPU interrupted in translated code **leaves its unit at
   the next row** (rule 2), handles the request, calls `quiet` and is sent on through the lookup table. So a unit that loops inside itself for ever is left as well, and no loop needs a check.
   **What the cache knows of a unit stays as long as its memory**, and is freed in the same step. It changes only as the page moves to another address, once every vCPU has been quiet since nothing leads there any more. But for the number of its run, which changes with the lock held while others read it. So a vCPU that left a unit may read it without the lock until its own next
   `quiet` (`Cache::origin`, `Cache::behind`): before that the unit's place cannot be another's, whoever dropped it.
   **The return stack holds host addresses**, so a vCPU empties both of its own before each `quiet`: it points them at a sentinel pair that matches no
   ARM address, and a return there goes to `Lookup`. It does so too if anything was dropped while it looked for code, as the look may get it a mark: a unit that has gone may lead to a gate that this mark opens. When the space changes, it empties EL0's, and of EL1's the entries for the low half.
   EL0 and EL1 have a stack each, not two addresses of one: ring 0 never returns through an address that ring 3 could write.
   Each has an unmapped page at both ends. A push that runs into one is no ARM fault: the monitor empties the stack and repeats the push. It is the push alone that is done
   again, so BL and BLR may have written X30 by then.
   **A vCPU that waits for another must not keep a CPU from it.** The host may have put that one off its CPU, as it does whenever it has less CPUs than threads to run, and then a
   waiter that spins does so for milliseconds. KVM tells the monitor who does not run (steal time). The waiter then sleeps for some microseconds at a time, and so does a vCPU that
   has just answered one that does not run. While all run, a waiter spins.
   **The cache's locks** are held with interrupts off and never while waiting for another vCPU, so whoever waits for one waits a bounded time.
6. **A page-table fill can lose a race.** Walk, write the x86 entries, full barrier, read again what the walk has read, and take them back if a word is another one. Whoever removes an ARM mapping writes, has a
   full barrier, and then looks into the x86 tables of the others: so the fill sees the removal, or the look sees the entry. An answer that maps nothing, such as a fault, is looked for twice as
   well: no `dsb` waits for a fill's walk, so a table may be given up and used for something else under it.
   **So can a translation**: the code changes after its page was copied, and the `ic` or TLBI finds no unit to drop yet. So `Cache::now` is taken before the walk and the copy, every drop is
   noted, and `place` refuses a unit whose frame or mapping was dropped since. The caller starts again from the walk. A unit that it
   has made by then is right for the page that it finds there if its own words are the same (`Image::is_of`), and needs no making again. After some tries
   the vCPU takes its interrupts first: a program may write code beside code that others run for as long as it likes.
7. **TLBI and `ic` are queued and finished at the `dsb`.** `ISB` has nothing left to do: such a `dsb` leaves the unit, and a write of a register that changes how code runs does, too. The host says which `dsb` that is: `Shown.unfinished` is not 0 from a TLBI or an `ic` on, of either level and whatever it dropped, until a `dsb` has finished it, or at once where no other vCPU has to be waited for. Any other `dsb`, of either level, is a locked operation in the unit: a program that writes code does one in front of each `ic`, for its stores. The `dsb` returns only when no vCPU uses what was dropped, or will.
   **It asks and waits only for vCPUs that are in translated code.** `enter` says that this vCPU is, in two words of its own: which x86 tables it uses, and that it is in units. Then it has a full barrier, works through the log of
   TLBIs, and compares the latest moment that a `dsb` has waited for with the one at which it was last quiet. If it was not quiet since, it ends at once with `Left::Interrupted`, and the runtime looks the unit up again. Every way out clears both words by plain
   stores, which come behind all of the unit's own loads and stores, as x86 keeps their order. A `dsb` says which moment it waits for, and has a full barrier before it reads the words. So either the `dsb` sees the
   vCPU there, and interrupts it and waits, or the vCPU sees the drop. One interrupt goes to all that are to be asked, for page tables and for code together.
   **Nor does it wait for one that the host keeps off its CPU, once that has the interrupt.** KVM marks a vCPU when it has left the guest (steal time), takes the mark away before it looks for interrupts, and hands
   those over before the guest's next instruction. The `dsb` sends, waits until that is done, and reads the mark. So whoever is marked then runs nothing of a unit before the interrupt: translated code runs with interrupts on,
   and every way into it with them off reaches a unit by `iretq`, `sysret` or a jump behind `sti`, where one that waits comes before the unit's first instruction. The marked vCPU's loads and stores are done, as a
   switch between threads is a full barrier. One case is left out: an access of which a byte is where the VM has no memory, or a store to memory that is read-only for it, by code that has it mapped as normal memory. KVM does that access itself, whatever of it is in RAM too, and may do so after the `dsb`. Only a kernel can map that.
   <a id="thrown-out"></a>**Nor for one that the host keeps out of the guest without a mark.** KVM marks no vCPU whose page the host has to fetch first, and with a disk behind that it takes from a millisecond to a second, for which everybody waited. So whoever has waited for 100 us makes the [call that empties that vCPU's TLB](#hyper-v). KVM throws out a vCPU that is in the guest and waits until it is out, and it doesn't wait for one that is out already. When the call is over the vCPU has been outside since the interrupt was sent, so it is where a marked one is, and all that is said above holds for it. That its TLB is emptied isn't used. The call says yes too if it names a vCPU that there isn't, and naming none means all, so each vCPU asks KVM for its own number at the start. **An access by hand is waited for all the same**: it goes on behind the interrupt.
   A vCPU that came out in the middle of an instruction does the rest of it, step by step, in the unit where it began, even if a `dsb` has returned meanwhile: ARM too may end an instruction that was fetched before. What it still
   loads and stores goes through the x86 tables as they are now.
   **It waits for what was dropped earlier for another reason as well.** A unit or a page-table entry thrown away to make room is gone from the tables, but a vCPU that has not been asked
   since may still be using it. The same holds when two vCPUs drop one page and the second finds the entry gone. A TLBI or `ic` that then finds nothing to drop has not finished until that vCPU has let go. `Cache` counts this in the `Moment` it returns, and for marks in a word of each vCPU.
   For page tables there is no such case: what a vCPU removes from its tables it removes from its TLB before it goes back to translated code.
   **Two that wait for each other both get on**, as neither is in translated code.
   **It waits for accesses the monitor does by hand, too** (devices, rare instructions, kernel-only low pages): one walks ARM's tables and then uses the physical address, with nothing in
   the x86 tables to show for it. So it is announced before the walk and withdrawn after the access, and a `dsb` waits for those announced before its TLBI. `Memory::read` and `Memory::write` do
   that inside, so `Stub::Mem` goes through them alone.
   **But not for one at a device whose mapping stands.** The VMM may take seconds to answer. So where `Shadow::device` knows the way, the vCPU says each word of ARM's tables that led it there, with the number of its
   announcement, and then reads no more of them until it has withdrawn that. A `dsb` reads those words again. If all are what they were, the access is no other than one that begins now, whatever the TLBI names, and nobody waits. If one has
   changed, or nothing is said yet, it waits as for any other. Who changes a mapping stores before its TLBI, so its own `dsb` sees that. This is for an access within one page. `Shadow::wait_until_alone` waits for all.
   **It does not wait for a look**: a walk of ARM's tables that ends in no access, as before a page of code is let in, or for what an instruction is or what `AT` answers (`Shadow::look`). Two things
   could go wrong without the wait, and each has a cure of its own.
   *The table on its way is another one's by now.* Before a kernel uses the memory of a table for anything else there is a TLBI for the entry that led there, and that adds to the log's end behind the
   kernel's store. So a look reads the log's end, walks, and reads it again. x86 keeps loads of plain memory in order, and all of the ARM system's RAM is mapped as such for
   everybody; a fence before the second reading has the compiler keep them too. So whoever has read a word that was written after the TLBI finds another end behind it, and looks again. A
   page of memory that the look reads at the end of its walk is no different from a table. After three times in vain it is announced as an access is, so that it comes to an end.
   *What it found is out of date when it is used.* No wait ever helped here, as the look is over by then: the `dsb` returns, and only then comes the mark for the page. **So what a look finds is a hint,
   and the mark has the last word.** Whoever gives a mark (a) has read what the run and its own vCPU were told so far *before* the look; (b) compares that with now, and sets the mark; both in one hold of the locks
   under which a TLBI tells and takes. If the TLBI had the lock first, (b) finds that something was told since, and there is no mark. If the mark was first, the TLBI takes it, and its `dsb` waits for the
   vCPU, which lost one. Without a lock it takes the order mark, full barrier, compare: 12.4 does so. A TLBI that takes no lock, as there is no code at its address, reads a count behind a
   full barrier: whoever brings the first code there raises that before its look, so either the count is seen, or the look is by the new entry.
8. **Code changes are seen by `ic`, not by watching writes.** EL1's `ic ivau` puts the units of the frame to sleep that the address is on, whatever address it was reached by, until they are compared (section 7). macOS's
   kernel does it for every page of code it brings in, and `ic iallu` only as a CPU starts. For `ic iallu(is)`, the words each unit was made from are compared with memory, and the units that
   differ are dropped. No dirty bit can stand in for that, as a device's writes set none. CTR_EL0.DIC reads 0, so that programs announce their code; IDC reads 1.
   **One `ic ivau` of EL1 does for the others of its page** until the next `dsb`. ARM puts an `ic` in no order with stores and other `ic`s but by a `dsb` between them, so the later ones may as well have been done with
   the first; whoever makes units of the page from then on has a copy of it that is no older. A kernel does 64 to 256 in a row. The host notes the page, by its address, in `Private.recalled`, and takes that back at a
   `dsb` and when the page tables become others; units of EL1 leave only for another page.
   **EL0's `ic ivau` only notes its line**, by its physical address, and the vCPU's next `dsb` works the lines off (`Cache::drop_lines`), before it waits for anybody. A program that writes code as it runs puts functions into pages
   that are run all the time: so the page stays awake, and whoever is in its other units doesn't notice.
   - Until that `dsb` has returned, every vCPU may run the old unit, the one that wrote included, as ARM lets it run what it had fetched. Who makes a unit meanwhile has the new words or the old ones: the first pass the comparison, and the
     second are found by it, or refused as the unit comes.
   - From that `dsb` on nobody enters the old unit, and it has waited for whoever was in it (rule 7). An `isb` has nothing to do, as the unit ended at the `dsb`; one without a `dsb` before it promises nothing in ARM either.
   - The lines stay noted until this vCPU does a `dsb`, of either level; another vCPU's does not count for them. ARM wants one of a kernel that takes a program to another CPU between the two. So that no kernel's mistake in that can lose a line, they are also
     worked off as the vCPU goes on by an `eret`, gets other page tables, or sleeps.
   - Lines of four different 16 KiB are noted at most. The next one has all of them worked off first, as if it had come behind their `dsb`.
9. **Order of memory.** Plain loads and stores are plain. LDAR and LDAPR are plain loads. STLR is `xchg`, or a store and a locked operation. DMB ISHLD and ISHST keep the compiler from
   moving accesses and emit nothing. DMB ISH and DSB are a locked operation. **The translator never moves, joins or drops a guest memory access**, except that all that one instruction
   accesses may be one access. Where such a store crosses into a page that faults, nothing is stored, and the instruction starts again. By-hand accesses to devices keep ARM's sizes.
   What leaves the unit keeps the same order: the runtime has a fence of its own at a `dsb`, as `syscall` and `sysret` wait for no store, and an STLR by hand has one before and behind it.
   **16 bytes at once.** The guest is told LSE2 (ID_AA64MMFR2_EL1.AT = 1), as every Mac has it and Apple's Objective-C runtime counts on it for its method caches. An aligned 16-byte
   `vmovdqa` (or `vmovdqu` to an aligned address) is atomic on every Intel and AMD CPU with AVX, by both makers' manuals. So LDP, STP and Q loads and stores use one 16-byte access (for a Q register that is more than ARM promises, which is each half, with LSE2 too), but for a base of SP or
   X29, which use two 8-byte moves: no other CPU reads a stack slot pair it was not given by an ordered store. An LDP of two 8-byte registers also uses two where bit 3 of its address is
   set, as ARM promises no more there, and the one access waits some 20 cycles if a half of it was just stored. Out of a vector
   register a value comes 5 cycles later than by a load of 8 bytes. So an LDP may have such loads beside its one access, to go on with sooner, if (1) that one alone decides: both are compared, and where they differ its value
   counts; (2) nothing that uses the value stands before the compare; (3) no register of ARM's that the address is made of has changed until all loads are done, and a fault of any is a fault of the whole instruction, which starts again or is done by hand;
   (4) the first load of all is at the lower address, as that is the one ARM tells. This is for memory only: a device's page is never in the tables, so it hears of none of them. CASP and 16-byte exclusives are `lock cmpxchg16b`. LSE2 also makes smaller unaligned
   accesses inside 16 bytes atomic. Intel promises that within a cache line. On AMD it is measured on
   Zen 3, 4 and 5, not promised: AMD promises it within 8 bytes only. `LITMUS_VARIANTS=200 LITMUS_ROUNDS=3000 cargo nextest run --release -p xlate --test litmus` shows it ("8 bytes at once"), so run that on another CPU before it is trusted.
   **8 bytes inside a wider access.** At an address that is a multiple of 8 and not of 16, ARM still promises that each 8 bytes of an STP or of a Q register are seen whole. We do such an STP or Q register in one x86 access of 16 bytes, and STP and ST1 of two Q registers, and LD2, LD4, ST2 and ST4 of whole ones, in accesses of 32. With AVX-512 LD4 and ST4 are one of 64, and LD3 and ST3 one of 32 and one of 16, but for elements of 64 bits. No maker promises anything of the parts of
   such an access, so we rely on what was measured: the test `whole` (crates/xlate/tests) has one thread store and another look, inside a line and over the end of one and of a page. It found no 8 bytes that were of two stores
   in 3 * 10^8 to 5 * 10^9 loads at each of eight places on Zen 4 (two cores, two threads of one) and Coffee Lake, and 10^8 on Raptor Lake (two large cores, two small ones, one of each), on
   28 December 2026, and none in 10^10 at each place on eight machines with a Zen 3 (EPYC 7763; two cores, two threads of one) the day after, nor in 10^9 at each
   place on four with a Zen 5 (EPYC 9V45) and seven with Xeons (6973P-C, 6975P-C, Platinum 8573C). It runs in the check for a second, so that a CPU that does otherwise tells us; on a new one, run it with `WHOLE_MS=5000`. The litmus shape "each half of 16 bytes at once"
   asks the same of translated code, at EL0 also over the end of a page whose next one lies elsewhere in memory. If a CPU fails, each of these accesses whose base isn't SP needs a test of its address and a second form: ten more tests
   for 1000 ARM instructions of macOS's programs, 1 % more x86-64 instructions.
10. **An address space is its ASID with the first table of its low half.** Our x86 tables and what each vCPU has found are a cache keyed by both: any of them may be thrown away at any time.
    An ARM CPU has a TLB of its own, so without `TTBR.CnP` two vCPUs may use one ASID for different programs at the same time, and one vCPU in turn, with a TLBI for itself alone in between. macOS does both, as
    its kernel for virtual machines has 8 bits of ASID and up to 2048 programs. **A TLBI speaks of ASIDs only, so it is for every space that the ASID has.** Nothing else says that a space has changed hands.
    `SpaceId::own` names a space by the ASID and a number that the monitor gives each of its low tables. A space owns no code: it is the name of what each vCPU has found there. A number is given again only after every vCPU
    has forgotten what it found in the space, with no vCPU in it: for a TLBI of all that the ASID has, or to make room, for the space that was used longest ago. **In EL1 the vCPU stays in the last space of EL0** until EL0 runs again, so the empty
    tables that kernels load in the middle of a switch are no space. EL0's `Ready` is `NOT` from the write that led elsewhere on, so that an ERET which stays in translated code does not go on with the last program's return stack.
    **EL1 has one space for all it runs, `GLOBAL`**, as the kernel's half is the same in all programs. What it has found by the tables of the low half, or by SCTLR, TCR and TTBR1 as they were, it forgets when these change, and what it has found in the high half when the ASID does, if some of it was for one ASID alone. It is in no code then: the write leaves the unit.

    **What a vCPU has found it keeps for each space that it was in**, so it comes back to a program with all it knew. The marks of the space it is in lie where gates read them, beside EL1's, and `Cache::go_to` puts others there. That is all a switch does to code.

    | A TLBI | What it takes, and from whom |
    |---|---|
    | By address, of an ASID, for all | The marks of the runs that have a page there, or one that any walk has found by a larger mapping with that address in it since the page last slept (`Mapping::bits`): of every vCPU for the ASID's spaces, and for EL1. And for every other space, if any walk has found the page's mapping global (`Asked::found`), as ARM has it that a TLBI of any ASID is for that |
    | By address, of every ASID, for all | The same, of every space |
    | Of an ASID or of everything, for all | All that every vCPU has found in these spaces. For an ASID also what EL1 has found by the low half's tables, and in the high half only where a kernel has code there that is one ASID's |
    | The same three, for this vCPU alone | Its own, for these addresses or spaces. It empties its return stacks and leaves the unit |

    **No TLBI touches a unit, a link or a table entry**, and none looks at what has changed: whoever wants to run the code again walks, the vCPU that does a TLBI by address for all at once. By address that is one walk for each vCPU that still uses the run, to the one page. After one of a whole space it is one for each page of a run, when the vCPU comes to that run again.
    ARM lets a kernel take a table out, do the TLBI, and only then clear the table and use its memory for others. So nothing that was found before a TLBI is good after it because the entry still says the same, and here nothing is: that walk begins at the first table.
    A `dsb` waits for a TLBI for all as for a drop, until every vCPU that may be in the code by a mark that was taken has been quiet. If no vCPU that is in one of the spaces has had a mark there since the last such wait, there is nobody to wait for.
    A vCPU that has not walked to a page before its entry changed doesn't get it afterwards, even if others still may run it, as each asks its own tables. One that had walked, and has not got the mark yet, looks a second time (section 7): if the TLBI has come meanwhile, it walks again, and else the TLBI takes the mark.

    **A drop may be overtaken by another.** The cache gives its lock up between two pages, so a second drop of the same may begin, or somebody come back, before the first is done. What the first wrote down at its
    start is then not its own any more. So each mark that is read after the lock was given up says whose it is:

    | Mark | Whose it is, and what if another began meanwhile |
    |---|---|
    | A frame's bytes may be others, since some moment | Of every drop of the frame: the moment only goes up |
    | All pages of that frame are asleep, so the next drop need not look | Of the note itself, by its number. A drop says so at its end only if the note is the one it met first. A comparison takes the note away, and pages wake after it |
    | When the last unit that a drop is for was cut or put to sleep, which its `dsb` waits for | Nobody's. It is looked up at the end, over all that has not been freed, whoever dropped it |
    | How much still waits to be freed, when units make room | Nobody's. It is counted for all, so two that make room at once make it once |
    | A space is to be left, and its number free again | A ticket. The last drop that was announced has it, and a vCPU that comes to the space takes it away |
    | Which of a run's pages a vCPU has still to look at | How far the run's log went, and how often the vCPU was made to forget, both read before the walk and again before the mark |
    | A page's unit that a vCPU found before it asked for the run's mark | Nobody's. It is looked up again with the mark. If the unit was cut meanwhile its jumps are as they were, and one may go straight to a page that has left the run since, which the mark says nothing of. And behind that look the vCPU has to have the mark still: the page may have left the run and come back to it, for a vCPU whose tables still lead there, which took the mark |

11. **PAN forbids ring 0 the pages of ring 3**, the `Cpu` and the lookup tables among them. So those have two addresses, one for each ring, and `rbp` and
    `lookup` change with the level. Translated code does not notice.
    **Coming from ring 3, the monitor takes from `Cpu` only what an ARM program could set itself** (X, V, SP, PC, flags, FPCR, FPSR, TPIDR_EL0, the exclusive monitor), and never a pointer.
    **A wild store of an ARM program reaches nothing that another program or the kernel uses later**: ring 3 can write its own `Cpu` part and its own return stack, and
    only read `Shown`, the lookup tables and translated code. The monitor writes those through ring 0's addresses.
12. **The monitor's memory that ring 3 must reach** (the `Cpu`, the return stack, lookup tables, translated code) sits at an address chosen at random at each start, between unmapped pages.
    An ARM program could still hit it with a wild high address, which real ARM would refuse. That is a known weakness inside the guest; the VM's border does not depend on it. On a wide machine none can, as each access asks (section 8).
    **A wild store of the ARM kernel (ring 0) can hit any of the monitor's memory.** What limits it: the monitor's text and tables of constants are read-only with CR0.WP set, its data and
    stacks lie between unmapped pages in the random slot, and a fault with an address in the slot stops the VM with a message. Test builds also check a sum of the monitor's text and a mark
    at both ends of each data block at every exit.
13. **What we do not know is an error, loudly.** An unknown word, system register or context bit ends in `Undefined` with a log line. Never a guess.

## 10. How a change is checked

| Part | Check |
|---|---|
| `a64` | Every encoding of a published ARM table decodes, and nothing the table lacks; registers and extensions are the table's; `against-llvm`: outside SVE, SME and AMX, each word prints as LLVM prints it |
| `xlate` | `a64-tests`: each case's registers, flags, FPSR and memory equal the ones a real ARM chip gave; again with each memory access made to fault and then done by hand, which takes the state from before the instruction. Blocks of many instructions too, also interrupted after every host instruction and with each access made to fault once, which must find the state between two instructions |
| Order of memory | `whole`: what the CPU has to do of itself (rule 9). `litmus`: several vCPUs store and load at once, in every way that ARM orders, and no round may end as ARM forbids. In a process, on Intel and AMD; in a VM through the bare program `order`, at both levels, inline and by hand |
| `cache` | Random insert, link, drop from several threads; no lookup ever returns a unit whose frame or mapping was dropped, one that a drop overtook between copy and `place` among them |
| `mmu` | Random page tables: `walk` equals a plain model of the ARM manual; `Shadow` on a simulated machine with store buffers and a TLB that fills by itself, at random and interrupted at every step |
| Which code a vCPU runs | `monitor`'s [order model](../crates/monitor/src/orders.rs): the real cache, runtime and spaces with a small guest, in every order of the vCPUs' steps that there is time for; no vCPU runs what an ARM CPU could not find there any more. A change to what `Codes`, or any other part of these, is asked for changes the model's guest in the same commit: otherwise the model goes on asking as before, passes, and shows nothing of the change |
| Monitor | Bare ARM test programs in `run-vm`; the same ones run on real ARM hardware |
| All | Traces against QEMU's translator, block by block |

## 11. Conventions

Rust 2024, the toolchain in `rust-toolchain.toml`, `#![forbid(unsafe_op_in_unsafe_fn)]`. License: GPL-2.0-or-later OR LGPL-3.0-or-later. No code copied from GPL or unlicensed projects; from an MIT or
0BSD one only with its notice, named in the commit. No Apple code in the repository, nor anything translated or recorded from it. No names of machines, people or paths in any text.

## 12. Pages of code without a space: what is built, and what is to come

**Built: pages have no space, each vCPU finds them by itself, and a run of pages has one mark** (section 7, rules 3, 4 and 10; steps 1 to 4 of 12.10). It has a simpler form than the text below, as whatever changes a page is under the cache's one lock. Finding one is not (12.8). The rest is to come, and needs what is said here:

| | Built | To come |
|---|---|---|
| Marks (12.1, 12.2) | One byte for each run and vCPU, for the space that it is in: a switch takes those of one program out and puts those of the other in. That a page is global is noted with the page | Sets behind tables of their own (branch `sets`), if a switch turns out to cost too much |
| Taking them (12.3), asking (12.4) | Under two short locks, the run's and the vCPU's, with the walks outside of them and a second look. A page that sleeps wakes under the cache's lock | Without that one, once each page has its own (step 7) |
| Doubt (12.5) | A set in doubt loses all it has found, at once and by whoever does the TLBI. It looks at a run's pages when it next comes there | The same |
| Runs (12.12) | Several for the addresses of one last-level table. Pages that don't stand for who asks leave together, for one new run, and whoever has the mark of the old one gets that of the new. The log is under the run's lock | |
| Sleep, `Recent` (12.9) | Kept for four: a page that nobody has been let into yet, one whose frame an `ic` named, one that may move, and one that is to make room if nobody comes back to it (12.5) | Gone |
| Moving (12.7) | As taking over: a page that sleeps, or whose run nobody has a mark for, once all were quiet. Links in and out are cut | Links that are cut are remembered |
| Finding (12.8) | By the page's record, with no lock: its place or its address gives the number, and the record the run, the entries, and `life` | The third index, by digest |
| Lookup tables | One for each context | One for each vCPU and context |

**Why.** At least 98 % of the lookups and links on a macOS desktop look for code that is there. What is missing is the word that this vCPU may run it, and that is asked for once for each link and each entry, while a TLBI and ARM's tables speak of pages. So it is asked for once for each page.

**The property that everything here serves: no vCPU is ever given what its own walk didn't find.** Every page of code that a vCPU runs, it has found by a walk of its own tables, with the right to execute, since the last TLBI that was for it. No other vCPU's walk counts. What it has found by a global mapping it has found for all spaces, as ARM's TLB has it.
That holds for the kernel's pages, the libraries' and a program's own, and ends the difference of plan.md, section 6, by which all vCPUs have one TLB for code.

### 12.1 What there is

- **A page of code** (`Code`) is what was made from one page of ARM code at one address in one context: units, gates, links. It has a **number**, below 2^17, and no space. All programs that have this page at this address have the same units.
- **Its place** is (frame, address, context), one at a time. It is a page of 16 KiB, or of 4 KiB where ARM's tables have those, as `CodePage.words` says now. **The size is part of the place** (bit 0 of the frame): four pages of 4 KiB that lie side by side are one of 16 KiB while ARM's tables say so, and are split again, and code for the words behind the first 4 KiB must not come along. With the MMU off, address and frame are the same, and there is a set of marks for that (`FLAT`). **Its words** are what each unit was made from, as now, and the digest of the whole page if it is known.
- **A mark** is one byte for a page's number: "this vCPU, in this space, has found the page by a walk of its own". 0: no. 1: found, for this ASID alone. 2: found, and global.
- **A set of marks** goes with each set of x86 tables that a vCPU has (`mmu::Key`: ASID and first table), so with a space, on one vCPU. EL1 has one set for each vCPU, as the high half is one for all spaces.
- **A gate** is in front of an entry that is reached from another page: `cmp byte [rbp + MARKS + number], 0; jne entry; mov rax, pc; jmp Walk`. Lookup tables and links between pages lead to gates. **Links inside a page are straight.**
  The `cmp` overwrites EFLAGS. **So an entry finds the ARM flags in their saved form**, as every entry does now; whoever changes that has to give the gate another test.

```rust
struct Code {                     // one cache line of what is read without its lock, then the rest
    life: AtomicU32,              // even: it stands. Odd: it goes, or moves. Goes up at both ends of that
    good_for: AtomicU64,          // the change of the frame that its units were compared for (12.5)
    place: (Frame, VaPage, Ctx),  // written only while `life` is odd
    starts: *const Starts,        // sorted (word, host): never changed, a new one takes its place
    asked: AtomicU32,             // when it was last asked for, in units of 2^20 cycles of the TSC
    left: AtomicMoment,           // once this has passed, no vCPU runs what a mark or a unit of it was taken from (12.3)
    leaving: AtomicU32,           // how many are taking marks or units from it right now, and have not written `left` yet
    lock: Lock<Inside>,           // units, words, digest, gates, the links that lead here
}
```

**Marks lie at one distance from `rbp`, for both rings.** Each set of x86 tables has a root of its own already. It gets a third-level table of its own for the monitor's slot, the same as the others' but for one entry of 1 GiB, behind which its marks are. So a switch between programs does nothing for them but the CR3 write that is there,
and the entries of the TLB have the right tag where the CPU has PCID. Ring 3 may only read them. **These tables belong to a set's number for good**, on each vCPU, and are not frames of `Shadow`: neither a TLBI nor a set thrown away gives them back, so an entry of the TLB under that number's tag can lead to no other set's marks. The leaves are not global, as such an entry would outlive a write of CR3; and whoever looks through another vCPU's upper half does not go down that entry.
Where a TLBI of an ASID empties that ASID from the TLB, the marks' own entries go too, which costs a walk for each piece and no more. A 4 KiB piece without any mark is one page of zeros for all, so a set costs 12 KiB of tables and what its marks touch: some 36 KiB for 35,000 pages, as numbers are given out from the lowest free one.

### 12.2 Who writes what

| What | Who writes it | Who reads it without a lock |
|---|---|---|
| A mark, from 0 | Its own vCPU alone, in 12.4 | Gates; whoever takes it away |
| A mark, to 0 | Anybody, at any time, by the rule of 12.3: it costs an ask and is never wrong | |
| `doubt` of a set | Anybody sets it, its own vCPU clears it | Its vCPU, on the way into translated code |
| `place`, `life` | Whoever holds the page's lock | Asking, looking again |
| `starts` | The holder of the lock, by one store of the pointer. The old one is freed as units are, once all were quiet | Lookups |
| A lookup table | Its vCPU writes entries; whoever drops code empties them | Units, stubs |
| A link | The holder of the lock of the page it leads **to**, by one store of 4 bytes | Units |
| `changes` of a frame | An `ic`, by a locked add | Asking, translating |

### 12.3 Taking marks: one rule for everybody

A TLBI, an `ic`, doubt, a drop, a move and step 6 of 12.4 all take marks, from others' sets or from one's own. Each does it so, for a page or for several at once:

1. `leaving += 1` of the page, a locked add. 2. The marks to 0. 3. **Full barrier.** 4. Read `in_use` of the vCPUs whose sets had one. 5. `left` is raised to `moments.next()`, and never lowered: two takers may come to this step in the other order. 6. `leaving -= 1`.
Between 1 and 6 nobody waits, takes a lock or is interrupted.

- **A mark of 0 does not say that nobody is in the page.** Another may have taken it a moment ago, with its vCPU still on the way out. So a `dsb` or a move that depends on nobody being there asks for `left`, whoever wrote it: read the mark, then `leaving`, then `left`. If `leaving` is not 0, take a `moments.next()` of one's own, and spin on nothing: it is later than the mark that one has seen go.
  Then wait until every vCPU has been quiet since. If that has passed, or no set in use had a mark now or since `left`, there is nothing to wait for.
- **A `dsb` interrupts only those that lost a mark, and now and then those that keep a page from being used again** (built). Whoever takes a mark that gates read notes at the vCPU when that was, before it gives that vCPU's lock back. The `dsb` asks each vCPU that is in code and has not been quiet since *its own* last loss. So it doesn't matter who took the mark, or how long ago: a TLBI that finds a vCPU without one, still on its way out of the page, waits for it too. It waits for a loss of another run as well, which that TLBI's `dsb` has asked for just then or is about to. As a page follows others to their run, whoever has the mark of the one it leaves and not of the other is noted as well: it may be in the page, and has no mark that says so. Memory is still freed only when all have been quiet, and a page that was dropped or put to sleep still has one moment for all. The others are those of section 7's `Moments::want`: the first `dsb` that finds such a note asks for it, and waits for them as for its own.
- **A page stays in the indexes by address and by frame until its `left` has passed**, also one that is dropped, moves or has lost its place. A TLBI or an `ic` has to find it.
- **Whoever takes a mark of its own set in use** empties its return stacks, which lead past gates. And it does not go on in the unit where it was, but by the ARM address, through a gate or a lookup: links inside a page are straight, so a loop in it would never come to a gate again.
- The barrier of step 3 has its other half in a switch (`in_use = s`, full barrier, then gates read marks): either the taker sees the set in use, or the vCPU sees the mark gone.

### 12.4 Asking: a shut gate, or an address that no table has

`Walk` and `Lookup` come here with an ARM address. The set in use is `s`. **This is the only place where a mark is set.** Every walk here, and every read of ARM's entries for a set in doubt or for a log (12.12), is a look in the sense of rule 7: no `dsb` waits for it, and it counts if no TLBI came since it began. So no word counts of a table that is another's by now.

1. Walk this vCPU's own tables with the right to execute: frame, global or not. A fault is walked for twice (rule 6) and is ARM's. If the mapping is larger than a page, note its size with the page, as now.
2. Find the page for (frame, address, context). None: 12.6 or 12.7 gives one. Read `life`, then `place`: `life` odd, or `place` not what was looked for: this is not the page, look on. An index may have been read just before a move.
   **Nobody waits here for a page that goes**: a new one is made beside it. It goes only once this vCPU too has been quiet, and who asks again and again is not.
3. If `changes[frame]` is not its `good_for`: compare first (12.5).
4. `s[number] = 1 or 2`. If it is the first mark in its piece of 4 KiB: the piece is published for others before that, and this vCPU drops the page of zeros from its own TLB.
5. **Full barrier.**
6. Walk again; read `life`, `place` and `changes[frame]` again. Anything else than before: take the mark, by the rule of 12.3 with all it says of one's own set, and back to 1. The page may have been marked before, and a return stack lead into it.
7. Find the word in `starts`, or translate it (12.6). Write the entry of the vCPU's own table, full barrier, read `life` again and look the word up in `starts` again: if `life` is another, or the word leads elsewhere now, empty the entry, back to 1.
   Who takes a unit away stores the new `starts`, has a full barrier, and then empties the entries that still lead to that unit.
8. Go to the entry, and not to its gate. **If this vCPU has been quiet since step 6**, as it may be when a translation needs room: only if the mark is still there and `s` is in no doubt. Otherwise back to 1.
   If another vCPU's TLBI took the mark behind step 4 and changed nothing for this one, it goes on with a mark of 0, rightly: its second walk was later, and that TLBI's `dsb` waits for this vCPU's next `quiet`, which empties the return stacks. From then on the page is asked for again.

**A shut gate never changes the link that led to it.** So where one link serves two programs that have different pages behind it, nothing goes to and fro. For the other program the runtime first looks into the vCPU's table: if that leads to a gate of another page whose mark is there, it goes to that, and asks for nothing.

### 12.5 What happens when

**A TLBI for all vCPUs, by address.** The guest has written its tables.
1. As now for the x86 tables: the log. 2. **Full barrier.** 3. Find the pages of code at these addresses, and those that were found by a larger mapping that has one of them, as now. Mostly there are none, and that is all. 4. For each of them take marks (12.3): in each set of each vCPU, in use or not, that is of the TLBI's ASID, or any set if the TLBI has none, or where the mark is 2. 5. The `dsb` waits for their `left`.
   EL1's set has the ASID that is in use, as code of one program alone may be in the high half too.
   A range with more pages than a set has marks goes over the marks instead.

**A TLBI for all vCPUs, by ASID or of everything.** 1 and 2 as above. 3. `doubt = 1` on every set of that ASID, or on all. 4. **Full barrier.** 5. Is one of them in use? Then `moments.next()`, and the `dsb` waits for that. A set not in use is waited for by nobody.

**A set in doubt** is looked through by its own vCPU before it runs code by it: `doubt.swap(0)`, a full barrier, and for each mark one walk at the page's address. If it leads to the page's frame, with the right to execute and as global as before, `life` is even and `good_for` is right, the mark stays; else it is taken (12.3). Looking through never sets a mark.
It speaks of the page that has the number *now*, so a mark from an earlier owner of the number is put right as well. A parent that forks keeps its marks so, and asks for nothing again.

**A TLBI for this vCPU alone.** By address: its own marks at these pages are looked at in that way, at once in the set in use, by `doubt` in the others. By ASID or of everything: `doubt` on its own sets, and the one in use is looked through at once. **Whatever its marks say, the vCPU lets go**: it empties its return stacks and goes on by the ARM address, through a gate. Another's TLBI may have taken its mark a moment ago, with this vCPU still in the page and that one's `dsb` not there yet. No other vCPU is concerned, and none has got anything by this one's walk.
macOS does one over the whole region of the libraries at a switch between programs of two regions. It costs one read of ARM's entry for each marked page, or, if the count says that this is too much, it takes the marks and keeps them aside, and the next ask for one of them needs that one read and no more.

**An `ic` for a frame.** 1. `changes[frame] += 1`, a locked add, and so a barrier. 2. For each page that has or had this frame, which the first index of 12.8 gives by the frame alone: take the marks in all sets (12.3). 3. The `dsb` waits as above. No lock is taken. `changes` is a table of 2^16 counters by a hash of the frame, never freed: two frames with one counter cost a comparison.
**`ic iallu`**: one counter for all, which is part of every `changes`, and `doubt` on all sets.

**Comparing** (step 3 of 12.4), under the page's lock: read `changes`, copy the page, compare the words of each unit. The digest of the whole page is the short way. Same words: all units, links and entries are as they were: macOS does an `ic` for each page of code it brings in.
Other words: if there is a page with this digest, address and context that nobody has a mark for, the frame becomes *its* place, and the old one stays without a place, for when its bytes come back. A place is given and taken with `life` odd, so that step 6 of 12.4 sees it. If there is none, and some units still match, these stay and the others go: code that a program adds to a page as it runs. If none matches, the frame gets a new page.
**`good_for` is the last store**: behind the new `starts`, the cut of straight links to units that go, and the emptied entries. Whoever sees it right goes in at once.
**A page without a place is given to nobody and found by its digest alone.**

**A switch to another program.** 1. `in_use = s`. 2. **Full barrier.** 3. `s.doubt`? Look through it. 4. Empty EL0's return stack. 5. CR3. No link, no entry and no unit changes.
If the vCPU has no set for the space, it takes the one used longest ago: `whose = nobody`, all marks to 0, `whose = the new one`, full barrier. Nothing is asked of others. `doubt` is never cleared but by a swap before looking through. **The memory of a piece of marks stays one for good**: a TLBI for the old space may still write a 0 there.
If EL1 has marks of value 1, which are code of one space, they are taken at a switch. A write of TTBR1, TCR or SCTLR is `doubt` on EL1's set.

**A vCPU that stops** has `in_use` at 0, and nobody waits for it. So it has let go first, as at a switch: its return stacks are empty and it keeps no address of the host's. When it goes on, it does steps 1 to 5 of a switch, to the set it had.

**After every `quiet`**, and before a vCPU enters translated code again, it reads `doubt` of the sets in use. Doubt about EL0's set while EL1 runs makes `Ready` for EL0 `NOT`, so that an `ERET` in translated code comes here first, as it does now.

**Room is made ahead of need**, so that hardly anybody waits for it: a vCPU that has nothing to do drops the pages that would go next, one at a time, while less than a 32nd of the room is left, and frees what went (`Cache::make_room_ahead`). All of it takes the cache's lock, so one such vCPU at a time does it: more of them would stand in the way of those that have work. Whoever places the first unit of a page drops up to two if less than a 64th is left, and doesn't wait. Only who finds no room all the same drops for room, has all vCPUs let go, and waits for them. That is a 64th of all: with 4 GiB some 2,000 pages, which take milliseconds, and the vCPU hears nothing meanwhile. So once 16 pages have gone it stops as soon as it is called (`Host::is_called`), here and in the wait for the others, takes its interrupts, and asks for the place again. By then there mostly is room, and else it goes on: what went and isn't free yet counts.
**Room in one piece** is made where it is to be (`Cache::make_room` with the bytes that were missing): the units of a page were made at different times and lie all over the area, so dropping old pages leaves short pieces, and one unit of 128 KiB once threw out nearly all others before a long one came about. So the units that lie next to each other go, whatever their pages, in the next stretch of the area that is long enough, and the search goes on behind it the next time. All vCPUs have to let go before any of it can be used, which takes some 300 microseconds on a host with fewer CPUs than vCPUs. So if another vCPU asks while that lasts, its stretch has 32 KiB at least, and the next units find room there without a wait. While one is alone at it no more goes than it needs: much of what lies in a stretch is still in use, unlike what the oldest pages have. What gets free there is held for a unit of the page and the length that it was made for, or whoever comes back late would find that others took a piece out of it, again and again. It counts as free, and nobody has to come for it: for the 16 that asked last something is held, and if no stretch is left for another one nobody has. As a program begins, several vCPUs come to the same long unit at once: whoever asks for a piece that is held for this page and length already, and only waits for vCPUs to let go, gets that one's moment, and nothing more goes. From the ninth time for the same unit on the oldest pages go. If less than a 64th is free in all, the oldest pages go as well, until as much is, so that not each unit needs this.
**A drop for room** takes whole pages, a 64th of the room at a time, and twice as much each time that this was not enough for the same unit, up to an eighth. That is counted by what it throws out itself, as others free it meanwhile. A page that somebody has asked for since they were last looked through is passed over once (`used`). But a page that is used all the time is asked for once and never again, and would look old. So pages sleep ahead of need:
**whoever places the first unit of a page puts up to four others to sleep, those awake for longest, while too few sleep**: none are wanted as long as an eighth of the room is left, and an eighth of all when nothing is, evenly in between. What is used wakes, at the price of a walk and of one ask for its run by each vCPU, and is young then. What goes are the pages asleep for longest, and those that are awake only if none sleeps. Of those awake, the ones that a vCPU has the mark of go last: eight are looked at under one hold of the lock, and nothing is put to sleep for it. If pages fell asleep only when room is short, all of them would wake at once.
**Before a page sleeps or goes for room, the links from other pages to it are cut 32 at a time**, and others may have the lock in between; whoever places a unit cuts 128 of such a page and leaves the rest to who comes next. Thousands may lead to one page: a library's in the case `rush` had 16,175, all undone in one hold. **Whoever makes room may leave the rest for later** when its vCPU is called: after 16 such steps, or after 4 if those took over 0.1 ms, as where all want room each step may wait for one of every other vCPU.
**One that went and comes back is on trial if the page that would go now has been used since**: a user who goes round more programs than fit needs next what nobody has used for longest, so each round would make all of its pages anew. Of those on trial a 32nd of all pages stay, and the oldest goes before any other, so a round keeps nearly all that fits. One of 16 stays in any case, and one that is there for as long as it was away is like any other. A page counts as used when it wakes or is asked for, and until it falls asleep, as a vCPU that has its mark asks nobody. What is known of a page that went, 128 bytes, is a part of the bytes for notes.
The page may have a vCPU in it as it falls asleep, and nobody waits for that: its code stays, and its ways out ask again. Whoever drops, moves or changes it later, or does a `TLBI` for it, waits for the moment that it fell asleep at.
What follows is how a page goes once each has its own lock:
1. Its lock; `life` odd; its place is taken away, so that who asks for it makes a new page. TLBIs and `ic` still find this one by the indexes. 2. **Full barrier.** 3. Its marks are taken in all sets of all vCPUs. 4. Links that lead here back to their stubs; entries for its starts emptied in each vCPU's tables; its own links out of the lists of the pages they lead to, one lock at a time (12.8). 5. Out of the index by digest. 6. `left` is raised to `moments.next()`.
7. **When all have been quiet since: out of the indexes by frame and by address, and its memory, its record and its number are free.** Nothing else is needed for the number: whoever set a mark late has seen `life` in step 6 of 12.4 and has taken it back, before its own `quiet`.

**One unit goes alone** (`met`, a comparison): steps 4 and 6 for that unit, inside links as well. Marks stay.

### 12.6 A new unit, a new page

A unit is made from bytes, so **only an `ic` can overtake it, no longer a TLBI**. 1. Read `life`, `place` and `changes[frame]`. 2. Copy the words. 3. Translate. 4. Under the page's lock: are `life` and `place` still those? If not, the page has moved or goes, and the unit has the wrong address in it: back to 1 of 12.4. Is `changes[frame]` still that, and `good_for` too? If not, compare with a new copy; keep it if it is the same.
5. Put its links to units of the page, then the new `starts`, one store. 6. The vCPU that made it goes there by 12.4 like anybody else.
An `ic` that comes after 4 finds the page by its frame, and takes the marks. `Recent`, the notes of the last 256 drops, goes.

**A new page is in the index by address first, then by digest, then by frame, and `life` is odd until it is in all.** It goes out in the opposite order. So whoever can find it by its frame knows that a TLBI finds it by its address.

### 12.7 The same page at another address

Programs at random addresses (PIE), and libraries too outside macOS, have the same bytes at another address: 90 % of the pages taken over in a macOS start. Code has its own address in it (`GuestPc`, gates), so it is not shared at two addresses at once.

A page is wanted at (digest, context) and another address, or in another frame:
1. **Move one that nobody uses.** Candidates are pages with this digest and context, the one asked for longest ago first. For each set that has a mark for it, walk *that set's* tables from its root: if they still lead to the page's frame, it is in use, and the next candidate's turn. If not, the program has ended or let go of it, and the mark is taken. The walk reads memory that may be another's by now, and can only be wrong in the choice.
   **A move takes two visits.** The first: its lock, `life` odd, its place taken away, full barrier, all marks taken once more, links in and out and entries taken away as in a drop, and then `left` raised to `moments.next()` whether there was a mark or not. For a vCPU without a mark runs a gate as well: it has read a link just before the cut, finds the gate shut, and takes the address from the gate.
   A later visit: if all have been quiet since that `left`, change its constants and its gates' addresses, give it the new place, put it into the indexes anew, and make `life` even. Pages that lost their place earlier need the second visit alone, so these are candidates first. For the one who asks now, if there is none of these:
2. **copy**: take the units from the file, or from those at hand, and place them, all at once. At most one in twelve needed that in a macOS start.

**A wrong link must not lead to a gate, not even a shut one**: `Walk` goes on at the address that the gate names, which is that of its own page. So a move cuts all links in both directions. **What is cut is remembered**, in a second step (12.10): the exit goes back to its stub, and the page at the *other* end of the link keeps a hint: the exit, the number of the page it led to, the word. Only a move can make two addresses fit again, so only a move looks: once `life` is even again, the page takes its own hints and tries each. It fits: linked. If not, the hint goes to the other end again.
A hint is never trusted. The exit's memory may be another unit's by now, or just being written, so linking by a hint **looks first**, under the lock of the page it is to lead to: is `life` of the exit's page even, the unit still in its `starts`, and the exit's own address the one of the word? Then as in 12.8, with the look behind the store. So nobody takes hints away when a page or a unit goes. A page has one for each exit, and 1,024 at most.
A build of 64 files makes 120,000 to 140,000 links anew and would make 11,000: counted with links that rest over a page's sleep, which is the same thing.

### 12.8 Finding without a lock, and a lock for each page

**The outline is agreed with whoever has `follow`; its text is theirs.**
- Three indexes, read without a lock: frame to its numbers, each with address and context; address to numbers; (digest, context) to numbers. What is taken out is freed once all were quiet, so a reader may hold a number until its own `quiet`.
  **Built, but for the third** (`pages`). An index has lines of 14 words, each with a number and some bits of the key, and the record says whether it is the one. A word never moves, so a reader needs no second look at the line.
  A reader takes from the record its `life` and place, the run, the entry, and what the entry's unit is called; then reads the run and `life` again. If they are the same, all of it was so at one moment, when the page was awake. If a drop comes behind that, it waits for this vCPU's `quiet`, as with a gate that was passed just before.
  `starts` is a sorted list and up to 16 entries that came later. What is there stays, but for the way in, by a gate or straight, which is one word. If there is no room for another entry the page gets a new list, and the old one is freed as units are. A new list is also what the page gets when some of its units go, so all that go for one reason go at once: a list has up to 16,384 entries of 12 bytes. If the allocator has no room for the new one, the whole page goes.
- **The number is the index of the record, the lock and the mark.**
- **A link** from an exit in page S to page T. It takes T's lock, and takes no lock of S. *Try* it; busy: go on without the link, the next pass makes it. 1. T's `life` still even, and the start still there; make the gate if there is none. 2. Claim the exit: compare-and-swap its `to` from none to T, as another vCPU may be linking it to another page at the same address, under another lock.
  3. Into T's list; store the 4 bytes. 4. **Full barrier.** 5. Read S's `life`, and whether the unit still stands: if not, take the link out again, under the same lock.
  **Who drops S** makes `life` odd, or marks the one unit as going; full barrier; and only then reads the `to` of each exit. If there is one, it takes that page's lock, reads `to` again, and takes the exit out of the list. So one of the two sees the other. Without that, T's list would keep an exit whose memory is somebody else's by the next cut.
  **A cut** writes the stub's distance first, and `to` = none last.
- **A unit is written before anybody can know of it** (built): `place` takes room from what is free, under a short lock of that alone, and writes the code, the relocations and the exits' stubs with no lock. Then it takes the cache's, looks whether the page changed since it was read, gives the exits their numbers and lets the entries be found. A unit that is refused there gives its room back at once. The lock of what is free is the last that anybody takes.
- **One lock at a time**, so there is no order of locks to keep. Held with interrupts off, never while waiting for another vCPU.
- Each vCPU has a piece of the code area and of the notes for itself. Only taking a new piece has a lock for all.
- `Known`'s key loses the space: (address, context) to entry and number, and the mark says whether it may be run.

### 12.9 What becomes of what there is

| Now | Then |
|---|---|
| `Key` with a space; units of a space, of a region, `GLOBAL` | A page's place, without a space |
| Regions, their parts, members and notes; `Shown.parts`, `second`, `Reloc::Region` | Gone. Programs share a library's page as they share any other |
| Sleep, waking, `by_age` of sleepers | Gone: a TLBI takes marks and touches no unit. That an `ic` finds the same words again is `good_for`; that what nobody uses makes room first is 12.5 |
| Taking over a page from another space | At the same address there is nothing to take. At another one, 12.7 |
| Lookup tables for each space, `idle`, `drop_tables`; `Gone`, `clear_to` | One table for each vCPU and context. No switch and no TLBI changes it, and there are so few that a drop empties its entries in all of them at once |
| `drop_mapping`, `drop_spaces` | `unmark(addresses, asid)`, `doubt(asid)` |
| `drop_frame`, `compare` | `changes`, `good_for`, 12.5 |
| `Recent` | `changes` and `life` |
| Numbers of spaces and their tickets (`Spaces`) | Only a set's `whose` |
| Rule 4's straight links in one part of a region | Straight inside a page, and nowhere else |

### 12.10 A gate is one way to ask, a mapping would be another

Everything above uses the marks by four operations: `mark(set, page)`, `unmark(set, page)`, `is_marked(set, page)`, and `way_in(page, entry)`, which gives the address that links and tables hold. With **a mapping**, a page's code lies at a place worked out from its ARM address, and a mark is the present bit of that place in the set's x86 tables:
`way_in` is the entry itself, a shut gate is a fetch fault, `unmark` also needs the vCPU's TLB, which it empties of it before it goes on, and links need no lists of who leads here. The pages, asking and its second look, `changes`, `life`, doubt, the `dsb` and rule 5 are the same.
A page then lies at one place for each address and context, so two frames at one address in two programs need two sets of tables below the root, as they have now. So nothing outside of these four may read a mark or build a gate.

With several x86 addresses for the same code, one for each distance between where it was made for and where it lies, programs that have a file at different addresses would share it. What has an ARM address in it now:

| Recipe | The address is |
|---|---|
| ADR, ADRP | The result |
| BL, BLR | What x30 gets, and the return stack |
| LDR of a literal | Where it reads |
| SVC | Behind it |
| A jump through a table of the unit's own | Taken off the table's entry |
| A gate; exits, faults and links | Where it goes; worked out from the page's key |

The five recipes have one `mov` of 8 bytes for it, which is patched when a page moves. With one x86 address for each distance it would be a `lea` from `rip` and a subtraction. With the distance in memory it is a load and an addition more, about 3 to 5 % more instructions in all code (an estimate), and each gate has to write it, as each file has its own: not worth it.

**In what order.** Each step runs macOS and lands by itself.
1. Finding without the lock (`follow`), on the keys of now, and the size of a page in its place.
2. Marks and gates for programs' own code, one mark for each run (12.12), in place of sleep at a TLBI; keys still with a space.
3. Marks behind a table of each x86 set. By itself it changes nothing.
4. **The space goes out of the key**, for programs, libraries and the kernel in one step, and with it regions, parts, sleep and `Recent`; `doubt` comes. The cache keeps its one lock, the tables for each space and its comparing by frame, and a page moves as taking over does now: when nobody has a mark for it and all were quiet since `left`.
   **This is the smallest set after which macOS runs on these pages throughout.** What follows is speed, in any order.
5. Links that are cut by a move and remembered, and the choice of what moves (12.7).
6. A page's units placed all at once, from the file or from units at hand (12.6, 12.7).
7. The indexes without a lock, a lock for each page, memory for each vCPU (12.8).

### 12.11 What it costs, what can end it, what is open

- **Counted: how often a page would have to be asked for.** Over 10 million in 6 minutes of a desktop ends it. The only number so far: pages were put to sleep 3.96 million times in 6.5 minutes, and with a mark for each vCPU it is estimated at four times that at most, without what a switch to a space that has lost its set adds.
- **Measured: what gates cost** (12.12). In front of every link to another page they take 2 to 4 %, which is too much, with the test in the 16 or 64 bytes before a unit 0.5 to 2 %. In front of links between runs alone: python and lua 0.2 % by the lower quartile and 0.0 by the least, SQLite 0.8 and 0.5.
- **Memory, for 8 vCPUs and 100 programs**: at most 64 sets for each vCPU, each with 12 KiB of tables and up to 36 KiB of marks, so 24 MiB at most, and 8 to 16 where programs' marks lie in few pieces.
- **Open: how many gates are passed in a loop or a fall-through over a page's border.** Such a pair could do with one test for each round. Only if the trial shows it.
- **Open: a set in doubt with many marks.** One walk is a read or two. At 1,000 marks that may be 20 to 50 us, some hundred times a second on macOS. The count of marks for each such TLBI decides between looking through and keeping aside (12.5).
- **Open: a process that goes to another vCPU** asks for its pages again there. An ARM CPU has the same misses, at a walk each. Setting the marks of a page's neighbours in the same go, one read each, would take most of it. Only after the count.
- **Open: the vCPU's one lookup table**, for programs that have different pages at one address: each has the entry written over by the other. The look at the table (12.4) doesn't help there. If the count shows it, programs get tables by a few bits of their ASID. Now all vCPUs share one, so two programs that run at once on two of them write over each other's as well. A miss there costs a look into `Known` for a page whose mark is there, and no walk.

**How it is checked.** The order model has the property at the top as its rule: a vCPU runs a page only if its *own* TLB could have it. The allowance for what others' TLBs have goes, for all kinds of pages, and whole local flushes are among its histories. It gets a step at each load and store that 12.2 calls lock-free.
**This text has a model of its own**, before there is code: [`orders::pages`](../crates/monitor/src/orders/pages.rs), with a lock for each page and stores that others see late. Each step can be left out there, and some history goes wrong then. A change to 12.3 to 12.8 or 12.12 goes into it first.
Histories to begin with: a mark set by a walk that a TLBI overtook; two TLBIs for one page, the second of which finds no mark while a vCPU is still in the page; the same with a drop for room, a move or an `ic` as the first; doubt set while a set is being looked through; a set taken for another space during a TLBI for the old one; a number given again with a mark still in a set not in use; an `ic` between a unit's copy and its `starts`; a page moved while a vCPU is still in it; an index read just before a move; a vCPU that takes a mark of the page whose loop it is in; code that changed while no program had it; a global page and a TLBI for another ASID.
The cache's random tests hold the units, links and constants to a plain model, and compare each unit's own address at every run.

### 12.12 A mark for a run of pages

**Why.** A gate behind every jump to another page costs 2 to 4 % (Core Ultra 9 275HX, whole programs in a process, both builds in turns, lower quartile: python 1.9, lua 3.2, SQLite 3.9, tcc 1.5, awk 3.1), nearly all of it for one more taken branch. Nearly all of these jumps lead to a page of the same file.

**A run** is the pages of code of one context that lie in one last-level table of ARM's (32 MiB with pages of 16 KiB) and always go together. **It has the number, not the page**, and a mark says: this vCPU, in this space, has found *every page of the run* by a walk of its own. So links inside a run are straight, and only lookup tables and links from other runs lead to gates.
The property of 12 stays as it is: no vCPU is given what its own walk didn't find.

**A run has a log** of its pages that somebody has to look at again: each entry is a page and nothing more, and each set of marks notes how far it has read. The log is a ring of 64. Whoever is 64 behind or more looks at every page of the run, also one that finds itself so far behind once it has read: who writes puts the new entry over the oldest before the end of the log says so.
**How far a set has read is a second mark**: it says that what is older in the log stands for this set. So whatever makes a set look at a run without its mark takes that back, and the set looks at every page before it gets the mark: doubt, looked through; a TLBI of its own for a page of the run; the set given to another space; the number given to another run. One reads where the log ends before one looks whether the mark is there.

| What | What it does to the run |
|---|---|
| A page comes to it, or wakes | It goes into the index by address and into the log; the marks of all sets but the one in use of the vCPU that brings it are taken, by 12.3; full barrier; **then that vCPU walks to it again** and reads `changes` again, as it may have the run's mark already. Something else: the page leaves the run before anybody goes in. **A straight link to the page is made only once all have been quiet since the marks went**: until that, a vCPU may still be in the run that has not walked to it. Until then a link goes to its gate, which is shut for those. **And who finds the page before the others' marks are taken waits**: it could go to another of its sets, which still has the mark, and enter by the entry that it has just written. So the look behind writing an entry asks as well whether the page is still in the run and not about to leave |
| A TLBI by address for one of its pages | Into the log; all marks are taken, as a page's were in 12.5. Nothing else: links, entries and units stay |
| `doubt`, a TLBI of everything | As in 12.5, for every page of each run that has a mark |
| An `ic` for the frame of a page | Into the log, and the marks are taken. Who asks compares first |
| **Asking** (12.4) for a page of a run whose mark is not there | Steps 1 to 3 for that page. Then for each other page of the log that this set hasn't read: one read of ARM's entry, in the last-level table that step 1 has found, still in the same walk as rule 7 sees it. If it still leads to the page's frame, with the right to execute, it stands. Then the mark, the barrier, and step 6 for the log: has anything come to it? Then back to 1 |
| Such a page does not stand, or the log names it 8 times | **It leaves the run**, for all. While it still has the run's number: cut the straight links to it and out of it, and empty its entries, as their gates test that number; full barrier; `left` of the run it gets = `moments.next()`; only then its number is that of a run of its own, and new gates are made. The asker needs not wait for anybody, but the next TLBI for this page does: a vCPU with the old run's mark may still be in it |
| A drop of the page for room | Its ways in and out are cut, `left` is raised, and it goes when that has passed, by 12.5. The run keeps its number and its marks. A page that sleeps to find out whether it is used leaves its run, and as it wakes, the one that it comes to loses the marks of all others |

**The mark is 2 if any page of the run is global**, so that no TLBI for another ASID passes over it. That is kept with the run and stays so: whoever asks for a page that is not global writes 2 as well, and who brings the first global page to a run whose mark it has writes 2 over it, before the barrier.

**What it costs.** A TLBI for a page of code costs each vCPU in that space one ask at its next entry into the run, with a read for the page itself. That is the number of asks of 12.4, and not more: a TLBI for *any* page of the run shuts all of it, but opens it again by one read.
What gets worse: the ask comes to a vCPU that runs in the run and would not have needed that page. The count that tells: asks for each TLBI that hits a page of code.

**Programs that differ.** Two programs can have the same page beside different others: a library's text beside another library. Then the run is right for one of them only. The second to ask finds a page that does not stand, and that page leaves the run. So runs get smaller until they are what always goes together, once and for good, and a run is never given to a program that has not all of it.
To begin with, a run is made for each (space, context, last-level table), as keys have a space in step 2. In step 3, for each (digest of the first page that came, context, table's address).
