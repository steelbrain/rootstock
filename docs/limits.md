# Known limits

What a user may run into. What differs from an ARM CPU in detail, instruction by instruction, is in [differences.md](differences.md).

## Protection

- **Pointers aren't protected.** Signing a pointer leaves it as it is, and checking one never fails. We chose speed. So a guest has less protection
  against its own bugs than on a CPU that checks them. In macOS, System Integrity Protection stays on.
- **On x86-64 the guest's kernel can write to the monitor's memory.** The host is out of reach: its border is the virtual machine's.
- **Meltdown.** On an Intel CPU with that fault, a program in the guest may be able to read the memory of the guest's kernel and of the monitor, which
  are both inside the virtual machine. It can't reach the host's memory this way. The monitor's log says so unless the CPU reports that it is free of it.

## Speed

- **A busy host.** When other programs keep the PC busy, the guest waits noticeably for its turn. Give a machine no more virtual processors than the host
  has CPUs free for it.
- **Programs that start others**, compilers and browsers run at about half of the host's speed: [the numbers](speed.md#how-fast-whole-programs-are-for-m7).
- **Loops of LDXR and STXR that take the first node off a list** stop the other virtual processors for some microseconds each. If several virtual
  processors do so at once while other programs keep the PC busy, one such operation can take milliseconds: 1.3 to 7.5 with seven of eight virtual processors on
  a Zen 4. No program is known to have met it, and most programs for newer CPUs use other instructions for this.

## macOS

- **Stutters.** With a program such as Chrome open, dragging and scrolling can stutter, more so with more virtual processors than the CPU has fast cores.
  On an Intel laptop CPU with two kinds of cores the cause was the CPU's clock: a picture that came late took the same instructions and the same cycles as the
  others, while the CPU ran at 2 to 2.5 GHz and not at over 3. What helps there is
  [no more virtual processors than it has fast cores](qemu.md#what-a-program-that-starts-macos-has-to-do).
- **Moments without an answer.** When a large program is started for the first time, all of macOS can stand still for a moment. So it can while virtual
  processors wait for the translation file: 1.8 s was the longest seen, on a busy host whose disk is reached over the network.
- **Programs for Intel Macs don't run**, as they need Rosetta.

## Linux kernels with 48 bits of address, on x86-64

Many distributions build their standard arm64 kernel so. They start in `run-vm` ([which ones](../crates/run-vm/README.md#linux-from-a-distribution)) and in
reims-vgpu's QEMU since 30 December 2026.

- **They run slower** than kernels with 47 bits or fewer. On a Zen 4, both with pages of 4 KiB, a build of many short processes took 19 % more time, and 21 % on
  four processors. Python took 22 to 25 % more. Of 23 programs that only compute, half took at least 6 % more, and the slowest 26 %.
- **Programs built with Go 1.26 or later.** About one start in 85 reads and writes files and pipes slowly, at some 14 MB/s. Go chooses by chance where a
  program's memory lies, and three of the 256 places that it may get belong to the kernel on an x86-64 CPU or lie right before one that does. What the
  kernel copies there is done by hand, a few bytes at a time. What the program does by itself is as fast as in any other start.

## Debuggers in a guest

- **Watchpoints** (`watch` in gdb) work on x86-64, but a program is slow while it uses memory near a watched address: each access to the same page is done
  by hand.
- **On arm64 hosts** there are neither watchpoints nor single steps.

## The host's clock

The host's time-stamp counter has to be steady. Where Linux keeps time by something else, as on some laptops, the monitor refuses to start and says so.

## A virtual machine as the host

In a virtual machine that is itself a guest, as at cloud providers, the system may stall for moments and could, rarely, run wrong: on one such host,
interrupts that go to several virtual processors at once seemed to arrive late or not at all.

## Windows 11

A trial: macOS 27 was started there on two PCs, one with an Intel CPU and one with an AMD CPU. A virtual machine can't be suspended to disk there yet.
[windows.md](windows.md) has the rest.
