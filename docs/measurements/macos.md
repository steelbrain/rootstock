# macOS

## Where macOS's programs wait

What the CPU's slots go to in translated code of EL0, six for each cycle: macOS 26 on 4 vCPUs from its first instruction over the login and some tools, middle of four starts, and two programs under
`run-user` beside their x86-64 builds. Counted by a Ryzen 7 8745H (Zen 4) with nothing else to do, 2026-12-26, translator of 6407b12a with X8 and X9 in registers for macOS.

| | macOS | tcc | tcc, x86-64 build | python | python, x86-64 build |
|---|--:|--:|--:|--:|--:|
| Instructions for each cycle | 2.05 | 2.81 | 2.40 | 3.28 | 3.25 |
| Slots with work that counts | 33 % | 46 % | 39 % | 53 % | 54 % |
| The front end has nothing | 31 % | 19 % | 21 % | 11 % | 14 % |
| The front end has too little | 9 % | 15 % | 18 % | 8 % | 13 % |
| The back end is full, mostly for loads | 22 % | 15 % | 13 % | 22 % | 12 % |
| Lines of code from L2, in 1,000 instructions | 16 | 20 | 7.1 | 8.4 | 3.4 |
| Lines of code from beyond L2 | 6.7 | 0.39 | 0.05 | 0.37 | 0.20 |
| Page walks for code, for data | 0.06, 0.15 | 0.01, 0.04 | 0, 0.06 | 0.02, 0.03 | 0, 0.04 |
| Branches guessed wrong, those through a register | 2.1, 0.23 | 1.8, 0.19 | 3.1, 0.57 | 0.9, 0.04 | 1.1, 0.07 |

**macOS's code is too large for the caches, and that is most of what sets it apart.** Half of the lines from beyond L2 are the same 1,430, and three quarters 5,360: code that is used all the time and falls out each time
others have run. They cost some 15 % of the cycles, by a fit over half seconds, which can't tell what the lines from L2 cost. For the same 59,784 samples as above our code takes 1.4 to 1.7 times
as many lines as ARM's, 26,700 against 18,000 in all and 200 against 140 in a quarter of a second, so at most 40 % of these misses are ours and the rest are macOS's own.
An ARM instruction takes 8.7 bytes, by how often each runs. To pack what runs without gaps, if one knew it, would save 40 % of the lines of a whole start, 17 % of the hottest half and none within a second. Smaller code
helps everywhere, so it comes first. Units at multiples of 16 and not 64 change the lines by 3 % at most.

## How a machine is set up

- **macOS gets 8 vCPUs**, and 4 on a host with 8 threads or fewer. With 8 the desktop came 22.5 s after QEMU's start, with 4 after 32.4 s. A menu took 98 ms from the press to the picture with either, and programs opened equally fast: a click's work is mostly on one thread. In minutes 3 to 6 after the start, when macOS still works by itself, all vCPUs together took 24 % of one core with 8 and 19.5 % with 4 (macOS 26 with 4 GiB, a Zen 4 with 16 threads and nothing else to do, disk image in memory, one start each, 2026-12-27).
- **The guest's RAM is put into 2 MiB pages before the start** (QEMU's `prealloc=on`, with a thread for each CPU of the host). 8 GiB took 0.32 and 0.33 s on a 13th-generation Core and 0.60 s on a Zen 4 (2026-12-28), and a laptop took 5.3 and 6.5 s for 16 GiB (2026-11-08). Without it a vCPU makes each piece at its first touch, holds QEMU's memory lock for that, and the others wait: up to 1.8 s at a time there. With 4 threads, on a Zen 4 whose memory was in pieces, 4 GiB took 8 to 16 s (2026-12-26), so a PC with little free memory pays for it. What would change it: taking the memory beside the rest of the start, before the first vCPU runs.

## How fast macOS 26 started

Seconds from the start of QEMU, macOS 26.6.2 from a disk that has started before, on a Ryzen 7 8745H (Zen 4) on which others used a CPU at most, 2026-12-26, monitor of 1282a6b8. No serial
console, no translation file. TCG is QEMU's own with a thread for each vCPU, and has the same firmware and disk; it ran once each.

| | 4 vCPUs | TCG | | 8 vCPUs | TCG | |
|---|--:|--:|--:|--:|--:|--:|
| SSH answers | 15.2, 15.5 | 80.0 | 19 % | 13.2, 14.2 | 73.5 | 19 % |
| A login over SSH is done | 16.5, 16.7 | 96.8 | 17 % | 15.2, 15.7 | 90.8 | 17 % |
| The process `loginwindow` has started | 7.3 | 33.8 | 22 % | 7.3 | 36.2 | 20 % |
| The process `WindowServer` has started | 7.4 | 82.9 | 9 % | 7.8 | 87.0 | 9 % |

The last two rows are by macOS's own clock, of the processes that run at the login: macOS may have had an earlier one that ended. They say when a process began, not when the screen shows something.

## What macOS's kernel asks of the CPU

From Apple's published kernel source and a count of the registers in macOS 27's kernel for virtual machines (`kernel.release.vmapple`), beside what Linux already uses. **Not in that kernel at all**, though
kernels for Apple's chips have them: guarded levels (GXF), SPRR and APRR, the KTRR and CTRR locks, the memory controller's (AMCC), Apple's interrupt controller with its IPI registers, and the performance
monitor. The monitor's log has a line for each register, word and call that nothing answers.

| Register or call | What it must do | State |
|---|---|---|
| `hvc` 0xC1000000 to 0xC1000006 and 0xC10000F0: the keys of signatures | Answer 0 and keep X1 to X3, or the kernel stops for good. About 30 000 calls in a billion instructions. Number 1 gives the first keys in X1 to X3 | Done. The keys are 0 |
| `hvc` 0x84000002 (CPU_OFF), 0xC4000003 (CPU_ON) | Switch vCPUs. At sleep each vCPU but the first goes off | Done |
| `hvc` 0xC400000E (SYSTEM_SUSPEND) | Sleep, then start at the address given. The kernel stops for good if refused | Done. QEMU is not told, so to it the machine is idle |
| `hvc` 0x8300FF01, 0x8300FF03, 0x8300FEFF, 0xC3000005, 0xC3000006 | Name the hypervisor and what it offers: the time since the host's start, its session, and a lock's waiter that sleeps until it is woken | The last one is there, for hosts with fewer CPUs than vCPUs: whoever has the lock, or the next turn at it, may have no CPU, and a waiter that sleeps gives one up. The kernel does without the others, and the log names each once |
| ICC_IAR0, EOIR0, BPR0, IGRPEN0 (_EL1); GICR_IGROUPR0, GICD_CTLR | The virtual timer, PPI 27, is in group 0 and comes as an FIQ. The kernel looks at CNTV_CTL first and at IAR0 after it, and may have stopped the timer when it writes EOIR0 | Done, in `gic` |
| ICC registers of group 1, SGIs | Devices' interrupts and those between vCPUs, by a driver that is not in the kernel's own file and so not in the count | Done as Arm's manual has them |
| CNTV_TVAL, CNTV_CTL | The only timer | Done |
| CNTP_CTL | Written, to keep the physical timer quiet | Done |
| CNTKCTL_EL1 | The clock for programs; an event for `wfe` every microsecond or so | Kept. `wfe` ends after a microsecond by itself, so no event is needed |
| ISR_EL1, `wfi` | Idle with interrupts masked, woken by one that waits | Done |
| SPSel, SP_EL0, SP_EL1 | The kernel runs on SP_EL0; SP_EL1 is for exceptions, whose vectors are then the first four | Done |
| ACTLR_EL1 | Read, changed and written back for each thread: x86's memory order, Apple's floating point | Reads 0, writes are dropped. AIDR_EL1 is 0, which says that there is none of it |
| S3_3_C15_\*, S3_4_C15_\*, S3_5_C15_\*, S3_6_C15_\* | Apple's own, 13 of them, each for a feature that an identification register would tell of | Undefined. macOS 26 to its desktop, under a CPU without them, touched none |
| S3_6_C15_C1_5, S3_4_C15_C2_7, TINDEX_EL0, TPIDR2_EL0, CNTVCTSS_EL0 | The same in the system's libraries, among them the way to write JIT code and a clock read that needs no barrier. They ask the kernel's page of features first | Undefined, as above |
| SVCR, SMCR_EL1, SMPRI_EL1, SVE and AMX instructions | Only if offered | Undefined. ID_AA64PFR0_EL1, PFR1 and SMFR0 say so |
| SCTLR_EL1, TCR_EL1 | All of its bits at once, among them some of extensions that this CPU lacks. The kernel doesn't check what stayed | Done: bits without a meaning stay as they are, and the log names them |
| TCR_EL1 at each switch between a program with pages of 16 KiB and one with 4 KiB | Give the low half the other page size | Right, but slow: that vCPU drops all of its x86 tables each time. A virtual machine hardly has programs of 4 KiB |
| APIAKey to APGAKey | Not touched: the calls above do it | Kept. No signature depends on them |
| TLBI by range, by address and by ASID, IS, OS and of one vCPU; AT S1E0 and S1E1; DC CISW, CIVAC and ZVA; IC IALLUIS and IVAU | As Arm's manual says | Done |
| DBGBVR, DBGBCR, DBGWVR, DBGWCR | As many as ID_AA64DFR0_EL1 says, for each thread that a debugger has set one in | Kept, without effect: [differences.md](../differences.md), section 6 |

**What has to be changed in Apple's kernel: nothing.** The firmware asks whether the calls for the keys of signatures are answered, and then leaves the kernel as it is. Shown on 26 December 2026 by a start of macOS 26.6.2 with 2 vCPUs: after a login over ssh, all 10,145,792 words of the
kernel's executable segments in memory were those of the kernel file on that disk, and each vCPU had made at least 65,536 such calls. Not covered: whether that file is as Apple shipped it, as a restore may have changed it; the kernel's data; and other versions of macOS.
