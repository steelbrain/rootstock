# 3. Register plan and state (`state`)

**Host registers while ARM code runs:**

| Host | Holds |
|---|---|
| `rsp` | The return stack: pairs of (ARM return address, host return address). Never an ARM value. One stack for EL0 and another for EL1 ([rule 5](rules.md)). All interrupt vectors switch stacks, so it needs no room below it |
| `rbp` | `&Cpu + 128` |
| `rax`, `rcx`, `rdx` | Scratch inside one ARM instruction |
| 8 of the other 11 | ARM registers, as the `Plan` says, wherever code goes from one unit to another |
| the last 3 | Nothing there. Inside a unit, the ARM registers that it uses most among the rest: the unit's **own** ones. On a wide machine ([section 8](wide-machines.md)) `r10` is none of them: it holds what is added to an ARM address |
| `xmm0`, `xmm14`, `xmm15`, and `k1` with AVX-512 | Scratch inside one ARM instruction. Upper halves of `ymm` too, and with AVX-512 all of `zmm`. Their 128 bits may pass something from one instruction to the next in a straight run, so whoever goes on in a unit gives all of `Frame.v` back |
| the other 13 `xmm` (29 with AVX-512) | ARM V registers, as the `Plan` says |
| `gs` base | Nobody's. Ring 3 can change it, so the monitor finds its per-vCPU data by the address of its own code, which each vCPU's tables have other pages at ([rule 11](rules.md)), and the stubs of EL1 find theirs by `rbp` |
| `EFLAGS` | ARM flags, between a flag-setting instruction and its use, as the side table says. DF is 0. AC is the inverse of PAN in ring 0 (section 8) |
| `MXCSR` | Follows FPCR, and with FPCR.FZ also FPSR; set by a write of either. Its flags are part of FPSR. Exceptions are masked, but for those after which x86's answer is not ARM's ([section 6](host.md)) |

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
    pub stub_behind: u64, pub stub: u64,  // what a stub of EL1 notes as it leaves: the address behind its call, and its number
    pub behind: Apart<49>,                // so that `regs` is 1424 bytes on
    pub regs: [u64; 256],                 // all other system registers, by `el1::Place`
    pub goes_to: [u64; 4],                // behind `parts` and what else a wide machine has: where the monitor has EL1's stubs go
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

**One plan per machine**, chosen at its start: `Plan::for_macos` where `Boot.firmware` is at 1 MiB, as in Apple's virtual machines, and `Plan::new` for all others. The monitor's log has the plan's number. They differ in two of the eight ARM registers, X8 and X9 for X2 and X21, as Apple's compiler and GCC pass things in others. Each has a second one for hosts whose clocks stand apart ([the counter](#the-counter)). Translated code and stubs hold for one plan and never ask which. A unit may move registers about inside itself (loops, functions), but is entered and left in the plan, and its side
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

<a id="the-counter"></a>**The virtual counter** is `(tsc * cntvct_mul >> 32) + cntvct_offset`. That is right only where the host's time stamp counter is stable. Where the host's Linux calls it unstable, KVM
moves each vCPU's as it is scheduled, the vCPUs drift apart by microseconds, and XNU panics on time that runs backwards. **So the VMM looks at the kernel's current clock source before the first instruction**
(`/sys/devices/system/clocksource/clocksource0/current_clocksource`). With `tsc` or a hypervisor's (`kvm-clock`, `hyperv_clocksource...`) the counter is right. With `hpet` or `acpi_pm` it tells the monitor, as below, and has a line in the log that says what the user can look at. Any other host is refused with such a sentence, and one where `KVM_GET_TSC_KHZ` fails. It is the clock source that tells: KVM's documentation has `KVM_GET_TSC_KHZ` fail on a host whose counter is unstable, but KVM gives the rate there all the same (read in Linux 6.12 and 7.3, seen on 7.3.8). The monitor refuses a CPU that doesn't say that its counter keeps its rate (CPUID 0x80000007, EDX bit 8), for a VMM that didn't look, so the VMM passes that bit on as KVM gives it. The bit is the CPU's word alone: it says nothing of a BIOS that has set the counters apart.
**Open:** a kernel that finds the counter wrong only while the machine runs.

**Where the VMM says that the counters are apart** ([`Boot.clocks_apart`](vmm.md#clocks-apart)) the machine has a plan of its own (`Plan::when_apart`, whose `apart` is set and whose number is another), so its code and its translation file are nobody else's. Each reading of the
counter is then raised to the last one that any vCPU was given: one word for all vCPUs, compared with a sign, and replaced by one `lock cmpxchg` if the reading is later. If another vCPU replaces it in between, the reading is what that one put there, as it was read meanwhile; nobody goes round.
- At EL1 translated code does it, by the word at `state::GIVEN` from the vCPU's registers, in ring 0's window. The monitor's own readings are raised too, a timer's and a saved state's among them.
- **Ring 3 doesn't have the word**: a program that wrote it would set every vCPU's time. So at EL0 `MRS CNTVCT_EL0` is done by the host, as a register is that units don't know, behind an `lfence`.
- A timer goes by its own vCPU's counter. So its interrupt never comes before its deadline, and up to as much later as that vCPU is behind.
- On every other host there is no such word, and no unit has one instruction more.
- **A VMM that has the guest's counter stand still while the host sleeps sets the counters there, and no offsets.** KVM makes an offset anew whenever the vCPU's thread gets to a CPU, and that of one CPU is wrong by seconds on another. But it has
  each vCPU's counter go by the kernel's clock, the host's sleep included, from the value and the moment at which it was last set by `IA32_TSC`. So the VMM knows where they are, and sets all to where they were. KVM takes a value less than a second from the one that it has for
  the same and keeps its own, so the first vCPU is set far away before. The others are given the first one's value, and KVM adds the time since then. Each vCPU's deadline is set again behind that.

## 3.1 Flags

```rust
/// Where NZCV is at some point of a unit.
pub enum FlagsAt { Saved, Borrow, Carry, Logic, FpCompare { swapped: bool }, SavedAnd(HostFlags) }
```
`Borrow`: in EFLAGS as x86's `cmp` leaves them (CF is the inverse of C). `Carry`: as `add` leaves them. `Logic`: C and V are 0. `state` has
`fn to_arm(at: FlagsAt, saved: u32, eflags: u64) -> u32`, its inverse `to_eflags`, and `fn from_arm(nzcv: u32) -> u32`, and nobody else interprets the saved form.
