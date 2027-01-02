# Known differences from an ARM CPU

## 6. Known differences from an ARM CPU

**Pointer authentication protects nothing here.** Signing a pointer gives the plain pointer, and checking one never fails, on x86-64 and on arm64 hosts. The guest sees the feature in its identity registers, its instructions run, and its keys can be written and
read, but a pointer that an attacker or a bug has changed is used as if it were right. So **a guest has less protection against its own faults than on Apple's hardware**, in macOS's kernel as in its programs. We chose speed. System
Integrity Protection stays on in macOS, as it doesn't depend on signatures.

What else a guest is less protected by:

| What | When |
|---|---|
| A program may be able to read its kernel's memory, and the monitor's, by speculation (Meltdown) | On Intel CPUs with that fault. Kernel, programs and monitor share one set of page tables, and the guest is told that its CPU is free of it. The monitor's log says so if the host's CPU doesn't say that it is |
| Branch targets are not checked (BTI), and memory has no tags (MTE) | Always. The guest is told so |
| The guest's kernel can write to the monitor's memory, if it stores to a wild address | On x86-64. The monitor's own code is read-only and it lies at a random place between unmapped pages. **The host isn't in reach**: its border is that of the virtual machine, which is KVM's and the VMM's |
| A program can reach its own copy of its registers, and read translated code and lookup tables, at an address where ARM would refuse it | On x86-64, if it guesses the random place. Its own stores reach nothing there that another program uses later, but the translated code that it could read may be another program's |
| Instructions take the time that the host's take, also with PSTATE.DIT set | Always. Code that relies on DIT for equal times has no such promise |

None of the following is a wrong number under macOS or Linux as far as we know. They are accepted, for what a check would cost:

| What | When | What a check would cost |
|---|---|---|
| Breakpoints and watchpoints in the registers DBGBVR_EL1, DBGWVR_EL1 and their like are for EL0 alone, and none goes by a context or is linked to one; the log says so | A kernel has some for itself, as a debugger of the kernel does, or for one program among several without writing the registers at each change | Those of EL1: a fault or a unit's end in the kernel's own code and data, with units of their own as for EL0 |
| Steps of EL1's own don't begin | MDSCR_EL1 has them on, and the kernel clears PSTATE.D by `msr daifclr`, not by an `eret`. Kernels begin a step by the latter | A test at every `msr` that changes the masks |
| An ordered access (LDAR, STLR, LDAPR and the like) is done, and not refused with an alignment fault | Its address is not aligned and it crosses 16 bytes. Its bytes are then not read or written at once | A test of the address at every such access |
| Any access is done, and not refused with an alignment fault | Its address is not aligned, and it is to a device's memory, or the MMU is off, or SCTLR_EL1.A is set | A test of the address at every access; for a device's memory alone, nothing in units |
| A stack pointer that is no multiple of 16 raises no exception | A load or store goes through it, and SCTLR_EL1.SA or SA0 is set | A test of it at every such access |
| A store-exclusive succeeds though another CPU stored other values since the load-exclusive and then the first one again | Unless something is left of a load whose address came from the value that the load-exclusive read, as with the first node of a list. So it succeeds where nothing was loaded between the two, and nobody can tell. It succeeds where something was loaded at another address: a flag of a class, a number on the stack, what a thread has for itself. And where a load by way of the value only decided, by a branch, whether to go on to this store, and is in no register or flag any more: an object's count goes up so unless a flag of its class says no. What was looked at can be out of date then. **Code that is right only because the store-exclusive also vouches for what was read in between can go wrong**: one that writes a number that it read at a fixed place, and relies on the store to fail if that number has changed since, or "take the last one if there is no next", which may take it though there is a next by now. The branch's other way may end in another store of the pair if that one is outside the translated unit. A source that is right with a load, the same work and a compare-and-exchange is right here too, as that goes by the value on every CPU: compilers make both of one source, by whether the CPU has LSE. In all other cases it fails, as on ARM ([interfaces/host.md](interfaces/host.md), "Exclusives") | Every such pair done as those that fail are: some microseconds, for which all other vCPUs stand still. An iOS simulator does such pairs all the time |
| A store-exclusive fails, each time | The program itself stored another value to the same place since the load-exclusive. A Mac's fails there too ([its recording](../crates/bare/answers/exclusives.txt)); another CPU's may succeed. A loop that goes on until one succeeds never ends here | A mark at every store between the two |
| NZCV has an older value in what an exception saves | A load or store faults, or an interrupt comes, where every way on sets the flags before it reads them. The program itself cannot tell; a debugger or a crash report can | The flags saved at every load and store behind a comparison |
| FPSR already has the exceptions of the next instruction in what an interrupt saves | The interrupt comes between that instruction's operation and its end. It is started again and has the same exceptions | MXCSR saved before every operation |
| Underflow (UFC) is not told of | A product, a multiply-add of singles or doubles, or a conversion to a narrower format is rounded up to exactly the least normal number. ARM looks before rounding, x86 after | A fifth to two thirds more for each such operation, and EFLAGS |
| Inexact (IXC) is told of too often | FPCR.FZ is set and a result is flushed to zero. x86 sets its flag before it traps | MXCSR saved before every operation |
| Input Denormal (IDC) is not told of | FPCR.FZ is set and a denormal operand meets a quiet NaN | A comparison of each operand with itself |
| DC ZVA and reads of CNTVCT_EL0 work in every program | A kernel keeps them from programs, by SCTLR_EL1.DZE or CNTKCTL_EL1. Linux and macOS don't | Nothing in units, but a set of its own for programs under such a kernel |

**Not offered, and the identity registers say so:** SVE, SME, the performance monitor, memory tagging, BTI, access and dirty flags set by the CPU, 52-bit addresses, pages of 64 KiB, RNDR, RAS, FEAT_AFP, AArch32 at any level, and FPCR's bits that trap exceptions. Virtual addresses have up to 48
bits; on x86-64 a kernel that uses all of them runs slower than one with 47 ([limits.md](limits.md#linux-kernels-with-48-bits-of-address-on-x86-64)). FEAT_FP16 and FEAT_FHM are there, but on x86-64 only machines for macOS, which are those with Apple's AES engine or vCPUs numbered in a row, are told of them:
x86 calculates in single precision for each operation in half precision and converts before and behind it, where a program that isn't told converts once. [`el1`'s `identity.rs`](../crates/el1/src/identity.rs) has every field, beside an Apple M3's.

An arm64 host has these differences and a few of its own: [arm64-host](arm64-host/README.md).
