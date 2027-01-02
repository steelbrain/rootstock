# Windows

**Rootstock runs on Windows 11 as a trial, on PCs with a CPU of Intel's or AMD's.** On our test PC, which has one of Intel's, macOS 27.3 comes to its desktop under it, and Linux to a shell. On a PC with a CPU of AMD's [a contributor](https://github.com/steelbrain/qemu-reims-vgpu/pull/38) had macOS 27.3.1 on its desktop. The monitor, which holds the translator, is the same file as on Linux. The other half is QEMU's accelerator for Windows,
which is part of [reims-vgpu's QEMU](https://github.com/steelbrain/qemu-reims-vgpu), branch `steelbrain/reims-vgpu-v11.2.0`, in `accel/rootstock`.
[Reims vGPU](https://github.com/steelbrain/reims-vgpu) has both in its nightly builds for Windows from that of 1 January 2027 on, and uses them for arm64 machines by itself, on a CPU of AMD's too.

| On Windows 11 | State on 30 December 2026 |
|---|---|
| The monitor and the translator | Work. No change was needed for Windows |
| macOS 27.3 under QEMU | Works on our PC: ten starts to the desktop, with programs opened and an orderly end. Two more had no desktop after 10 minutes, as other work kept the PC's disk busy |
| Linux under QEMU | Works on our PC, to a shell |
| QEMU's accelerator for Windows | Public, in reims-vgpu's QEMU |
| Translated code kept for the next start | Works here, with the accelerator |
| Pausing a machine | Works. Its clocks stand meanwhile |
| Suspending a machine and going on later | Not written |
| PCs with a CPU of AMD's | macOS 27.3.1 on one, a Ryzen 5 7600, by a contributor's report. The monitor's own tests and the ARM programs pass on another, an EPYC 7763. [What is different](#amds-cpus) |
| Other PCs | Not tried: no graphics card of AMD's or NVIDIA's, nothing older than Windows 11 |

The accelerator uses the Windows Hypervisor Platform, in KVM's place. That is a feature of Windows, which a user has to switch on once, as an administrator, and restart. Virtualization has to be on in the PC's firmware.

## What you can try, and help with

The monitor's own tests and small ARM programs run on Windows without QEMU, from this repository alone: [crates/run-vm](../crates/run-vm/README.md#on-windows) has the commands. They have run on one PC. **What helps most is a run on another one**, above all with a CPU of AMD's or a newer one of
Intel's: open an issue with the CPU, the build of Windows, and the output, whether it passed or not.

macOS itself you can try with [Reims vGPU](https://github.com/steelbrain/reims-vgpu/blob/master/docs/install.md), and `reims-ctl report` puts together what a report needs. Whoever wants to write a part can take suspending whole: see [the table at the end](#what-differs-from-linux).

## What runs

All of it on one PC, on 29 December 2026: an i7-8700B with 12 threads, Intel's UHD 630 and Windows 11, build 26300. Nothing was tried with a card of AMD's or NVIDIA's.

- **macOS 27.3** under QEMU, with the graphics device of Reims vGPU: to the desktop, programs opened, and shut down in order, in ten starts. One of them opened Safari, Calculator, System Settings, Maps and Notes. With nothing else on the PC, 6 vCPUs and 6 GiB, the
  desktop came after 119 s without a translation file, after 83 s with an empty one, and after 61 s with the file of the start before; one start each. The first of them read macOS's image from its disk, which is slow there, and the others found it in Windows' cache.
- **Linux** 6.18 with 16 KiB pages under QEMU, to a shell that answers, with 1 and 4 vCPUs.
- **The monitor's own tests** (`crates/run-vm/tests/machinery.rs`), 19 of them. Two are left out, as they need a Linux host.
- **All 42 ARM programs of `bare`** saw there what they see on an Apple chip. This CPU has no SHA instructions, as no other of our x86-64 hosts.

The last two run by [`run-vm`](../crates/run-vm/README.md), a program of its own without QEMU, which can't start Linux there. By Microsoft's documentation all functions that the accelerator calls are there from Windows 10, version 20H2, on; for x2APIC mode and the clock's rate it names no version, and nothing older than Windows 11 was tried.

**Known gap: a write can be lost while a program hands its own memory to the graphics card.** Windows writes the first byte of each 4 KiB page back as the driver imports the page, so a write to that byte by another thread, or by QEMU, in that moment is gone.
It happens in a test that is made for it, by Vulkan and by Direct3D 12. No program in macOS has shown it. The card's own memory, which the guest gets mapped, isn't imported. The way out is to keep all vCPUs out of the guest during an import. In the test no write was lost then. The accelerator can do that, and has the machine's clocks stand meanwhile, so the guest doesn't see a long one. Without other work on the PC such a stop took 0.09 ms in the middle of 4,600, and 41 ms once,
as the driver's call took that long. With all CPUs in use by other programs the longest was 645 ms. macOS had 2 imports in a minute at rest, and some 30 while a program opened. The graphics device doesn't ask for it yet.

## AMD's CPUs

Until 29 December 2026 the monitor ended there at its start. It had its timer come at a value of the time-stamp counter, and no CPU of AMD's that we have seen has such a timer (TSC deadline). KVM makes one for every machine by itself. Windows gives a machine only what the CPU has: one that asks for it
all the same is made without an error, and doesn't get it. Now the monitor goes by the older timer of the interrupt controller there, which counts down: [interfaces/vmm.md](interfaces/vmm.md#timer).

It was tried on an EPYC 7763 (Zen 3), in one of GitHub's machines with 4 threads and Windows Server 2025. All ARM programs of `bare` passed, and 17 of the monitor's own 19 tests. The other two have 16 and 20 vCPUs and ran out of time there; with that timer they pass under KVM, and under Windows on our i7-8700B.

macOS came to its desktop on a Ryzen 5 7600 (Zen 4) with Windows 11 and 0.1.0-beta.6, by the report of [who made QEMU pass the rate on](https://github.com/steelbrain/qemu-reims-vgpu/pull/38): macOS 27.3.1 with 4 vCPUs, graphics and sound, for 95 minutes at most, mostly idle. The timers of a small ARM guest came some 30 µs late there and none early. Nobody has tried yet to pause a machine there.

On the EPYC that timer comes some 28 µs late, in the middle of 256, whether it is set for 100 µs or for 10 ms, and never before 100 µs: see "A timer" below. A time that is over already needs no timer, and that interrupt comes after 12 µs.

This is all that the monitor asks a CPU for at its start, and what Windows gives a machine of it:

| What the monitor asks for | Our i7-8700B | EPYC 7763 |
|---|---|---|
| The TSC deadline timer, or the rate of the other one | Yes | Only the rate, which the VMM passes on |
| x2APIC | Yes, if the VMM asks for it, as it does | The same |
| A time-stamp counter of constant rate | Not said to the machine, on either. The VMM says it from the host's own CPUID | The same |
| XSAVE, CMPXCHG16B, SSE4.2, POPCNT, PCLMULQDQ, AES, FMA, F16C, MOVBE, LZCNT, AVX2, BMI1, BMI2, FSGSBASE, SMEP, SMAP, NX, SYSCALL | Yes | Yes |

What it uses where it is there, and does without elsewhere: PCID, INVPCID and SHA are there on the EPYC. AVX-512, which AMD has from Zen 4 on, hasn't been seen there yet, as neither CPU has it. Nothing says whether `mwaitx` leaves the machine there, so a vCPU without work watches a word in a loop
before it sleeps. The monitor doesn't use INVLPGB, which some of AMD's CPUs have.

## What the monitor is promised

| What the monitor is promised | On KVM | On Windows |
|---|---|---|
| vCPUs numbered 0, 1, 2, each with a local APIC in x2APIC mode | `KVM_CREATE_VCPU`, `KVM_CAP_SPLIT_IRQCHIP` | `WHvCreateVirtualProcessor`, `LocalApicEmulationMode` |
| All but the first wait until one starts them | `KVM_SET_MP_STATE` | The register `InternalActivityState`, set to 0 |
| Memory | `KVM_SET_USER_MEMORY_REGION` | `WHvMapGpaRange` |
| CPUID | The VMM gives the whole list | The platform gives it, and the VMM replaces one leaf: 0x80000007, which doesn't say there that the clock has a constant rate |
| The clock's rate | `KVM_GET_TSC_KHZ` | `ProcessorClockFrequency` |
| A timer | At a value of the time-stamp counter, on any CPU | The same where the CPU has it. The other one's rate is `InterruptClockFrequency`. Neither comes before 100 µs are over, on Intel's CPUs as on AMD's: on the i7-8700B one that was set for 20 µs came after 120, by either timer. So a guest that sleeps for less than 100 µs sleeps for longer. macOS seldom does: in a second in which a window was dragged it set 120 to 600 timers for less than 100 µs, and at most 8 of them were what a virtual CPU without work waited for (its records on Linux, 29 December 2026). Set for 100 µs it came 20 µs late there, and for 1 to 10 ms 30 to 130 µs, in the middle of 256 while a disk was copied beside |
| A call, by `out` to a port | An exit behind the instruction | An exit before it, and the VMM moves `rip` on |
| An access to a device, by a `mov` | An exit with the address, the size and the value. KVM ends the instruction | An exit with the address and the instruction's bytes. The VMM decodes the `mov` and ends it. `abi` promises which forms there are |
| An interrupt from the VMM | `KVM_SIGNAL_MSI` | `WHvRequestInterrupt` |
| A vCPU stops when the VMM wants it to | A signal to its thread | `WHvCancelRunVirtualProcessor`, again and again until it has stopped. A call between two runs ends the next one at once, and several calls end only one, by a test: the documentation doesn't say it |
| Whether `mwait` stays in the machine | `Boot::mwait_leaves` is 0 if KVM allows it | It is 1, so the monitor uses none |

What the monitor takes from KVM alone, as the time that a vCPU was without a CPU, CPUID doesn't offer there, and the monitor does without.

## What differs from Linux

The accelerator has 2,800 lines, and the one for Linux 4,400. The last column says what is still open. The sizes in it are guesses.

| Part | On Linux | On Windows | Open |
|---|---|---|---|
| Devices | QEMU's. The accelerator hands each access on | The same ones. It decodes the `mov` by itself | Done |
| vCPUs, interrupts | Start, CPUID, run loop, calls, threads, stopping | The table above, in C | Done |
| Memory | Ranges, some of them read-only, and a doorbell by which the monitor calls without an exit | Ranges and read-only ones. While one is mapped or unmapped, accesses to it come out, some of them as if it were mapped, and the vCPU makes them again. In a trial where three vCPUs and a thread of the host wrote to such a range, no write was lost. The platform's doorbells are for addresses in memory and not for ports, so that call is an exit | Done |
| The monitor's memory | Linux gives it as it is touched | Windows counts what a program could use, whether it does or not. So the monitor's is asked for in pieces of 2 MiB, each when a vCPU first comes there and brought in as a whole, up to a quarter of what Windows has left at the start. Of 4,064 MiB, 1.1 GiB were touched when macOS had its desktop and 1.5 GiB half a minute later. If Windows refuses a piece, the machine stands still until there is one | Done |
| Speed of memory | Large pages, and how much the host can spare | The first touch of 4 KiB takes 10 to 20 µs, so a thread has to have the memory ready before: `WHvAdviseGpaRange` takes 167 ms for 1 GiB. The monitor's own is brought in 2 MiB at a time, in some 1 ms. Expect no large pages: Windows gave none by itself, not by the seven ways tried, and by request they need a right that an ordinary user doesn't have. On Linux, a login of macOS took 36.3 vCPU-seconds with 31 % of its memory in large pages and 33.0 with all of it, one start each on a Zen 4 | Small: 100 lines |
| Translation file | Reads that tell whether the host has the bytes in memory already (`preadv2`), holes (`fallocate`), eventfds | A sparse file. A read begins on the vCPU's own thread, and Windows ends it at once if its cache has the bytes. If not, the vCPU goes on and asks again, as nothing tells it when the read has ended. On NTFS a copy of the file takes its full length, 64 GiB, so leave it out of a copy of the machine's folder: it is made anew | To count how many reads come too late on a PC with an ordinary disk |
| Suspending | Registers and the APIC by some 20 calls of KVM | Other calls for the same | Middle: 400 lines |

How fast it feels has not been looked at. [measurements](measurements/hosts.md#kvm-and-the-windows-hypervisor-platform) says that short sleeps end 20 to 30 µs late there.
