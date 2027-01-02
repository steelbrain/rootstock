# Hosts

## KVM and the Windows Hypervisor Platform

On 28 December 2026 one image of ring 0 ran under the Windows Hypervisor Platform (an i7-8700B of 2018, Windows 11, build 26300) and, byte for byte the same, under KVM (an i9-13900H of 2023, Linux 7.3). Each number is the middle of 300 to 2,000 rounds, in
microseconds. Windows has two: at the full clock, and after builds had heated the machine, whose clock was up to 30 % lower then. KVM's machine had other work beside. The CPUs are five years apart,
so times say nothing, and ratios say something from about three on.

| What | Windows | KVM | Ratio |
|---|---|---|---|
| `out` to the VMM and back | 4.1, 7.1 | 2.1 | 1.9 to 3.4 |
| A read of a device's page, done by the VMM | 4.8, 8.3 | 2.6 | 1.8 to 3.2 |
| `cpuid`, which the hypervisor answers | 0.37, 0.57 | 1.2 | below 1 |
| A page that is not mapped: the exit, and the VMM maps it | 29, 45 | 15 | 1.9 to 2.9 |
| **The first touch of 4 KiB that are mapped** | 9.9, 14 | 1.3, and 0.02 with large pages | **7.5 to 11** |
| The VMM interrupts a vCPU that runs | 1.4, 2.1 | 1.1 | 1.3 to 1.9 |
| A vCPU interrupts another that runs | 1.2, 1.8 | 1.2 | 1.0 to 1.5 |
| A write of the APIC's end of interrupt, command, deadline | 0.40, 0.61, 0.48 | 1.5, 0.9, 0.8 | below 1 |
| **A vCPU ends the `hlt` of another, after 100 us** | 20, 27 | 1.5 | **14 to 19** |
| The same after 2 ms | 54, 34 | 16 | 2.1 to 3.3 |
| **The timer ends a `hlt`, after 100 us: how late** | 18, 31 | 0.6 | **31 to 53** |
| The same after 2 ms | 29, 39 | 13 | 2.3 to 3.1 |
| CR3 with the flush, without it, `invlpg` | 0.06, 0.05, 0.07 | 0.07, 0.06, 0.07 | 0.9 |

`rdtsc`, CR3 and `invlpg` don't leave the machine on either. What is over three times KVM's, or missing:

1. **The first touch of the guest's RAM, 10 us for 4 KiB**, whether the host has the page already or not: some 20 s for 8 GiB. The platform can have a range ready before (`WHvAdviseGpaRange`, "populate"): 0.8 us a page and 0.08 us at the touch.
   QEMU does so for the main RAM on Windows, on a thread of its own. By its authors' measurement with an x86-64 macOS on up to 8 GiB: 167 ms a GiB for pages that the host has not got, and the first picture after 19 to 20 s instead of 23 to 25. To do for us: the same for
   the monitor's own memory, which is no part of that RAM: 1.9 GB after macOS's login are some 5 s of first touches, on the vCPUs, while a user waits.
2. **The end of a short sleep, 20 to 30 us.** By its defaults KVM watches for up to 200 us before it lets the CPU go, so there a sleep of 100 us is none. Nothing of that kind shows on Windows. The monitor watches itself before it halts, for as long as a sleep takes to end by its reckoning: 12 us at most where the
   CPU has no `umwait` for it (`patience::Own::watches`). That is less than a sleep costs here. To do: reckon with 30 us on this platform.
3. **CPUID does not say that the time-stamp counter has a constant rate**, and the monitor does not start without. The VMM can answer that leaf itself (`WHvPartitionPropertyCodeCpuidResultList`); tried, and then all 21 things are there that the monitor asks for. PCID, INVPCID and pages of 1 GiB are there too.
4. **No `mwait` and no performance counters by default.** The monitor uses neither but for `samples`. This CPU has no `umwait`; whether the platform passes it on where there is one is open.
5. **What the monitor has from KVM alone** (`x86::kvm_features`). On Windows CPUID names no hypervisor, so all of it is off, and what then holds is what holds on a KVM without it. The platform has a property for a hypervisor's features
   (`WHvPartitionPropertyCodeSyntheticProcessorFeaturesBanks`), which the VMM would have to set first; not tried. What stands there instead, by
   Microsoft's [specification for guests](https://learn.microsoft.com/en-us/virtualization/hyper-v-on-windows/tlfs/tlfs):

   | From KVM | On Windows |
   |---|---|
   | How long a vCPU had no CPU (stolen time) | A vCPU reads how long it has run itself, in 100 ns (`HV_X64_MSR_VP_RUNTIME`). What is missing to the clock, less its own sleeps, is the same. For another vCPU: nothing found |
   | The mark that a vCPU has no CPU now, by which a waiter naps, and a `dsb` doesn't wait for one that runs nothing | Nothing found. How late a vCPU goes on that was kicked for a lock, the monitor measures by itself ([`kicks.rs`](../../crates/monitor/src/kicks.rs)). A waiter may tell the hypervisor that it has waited for long (`HvCallNotifyLongSpinWait`), which "allows the hypervisor to make better scheduling decisions" |
   | A vCPU that wakes another one, which has no CPU, hands its own CPU to it (`KVM_HC_SCHED_YIELD`). On a full host that is what a user feels most | Nothing found: none of the 28 calls in the specification's list names a vCPU to run. `HvCallNotifyLongSpinWait` takes only how long the caller has waited |
   | The host's watching before a sleep, switched off as the monitor watches itself | Nothing found, and by item 2 there is nothing to switch off |
   | The end of an interrupt told in memory, without an exit | The same: a bit in the page that a vCPU shares with the hypervisor ("EOI assist"), taken out by the same `btr`. The write that it saves takes 0.4 us here |

## What an arm64 host could still win

What is left to win there, as a share of the time on that CPU, counted by kind of trap on 2026-12-28. Nobody works on it, as each is small and only programs that start others or live on system calls would show it:

| | Starts and ends of a small program, 3.1 times an ordinary machine's | A pipe by 4 KiB, 1.5 times |
|---|---|---|
| First run of a page of code in a new program, 70 a start | 8 %. To map the pages around as well would win 4 to 5, less for signed programs, if finding out what a page needs cost next to nothing. As it is, it wins nothing | |
| Faults of the kernel's own accesses | 8 % | |
| Writes of the registers that name the page tables | 3 % | 7 %, of which only a part can go. How much isn't known |
| `ERET` and `SVC` | 4 % | 6 % |
| Two registers of the thread, written at each switch | | 3 %: a stub could do them |
| `TLBI` of an address space, and of a page | 3 % each | |

The rest of what these take longer isn't told apart.
