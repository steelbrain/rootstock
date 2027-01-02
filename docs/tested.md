# What runs, and on which PCs

Only what has run. [plan.md](plan.md#what-is-proven-and-where) says how each was tested, and [limits.md](limits.md) what falls short.

## What a host needs

| To run | It needs |
|---|---|
| A static arm64 Linux program, as a command | x86-64 Linux or macOS, or arm64 Linux. No rights, no virtual machine |
| A whole system on x86-64 | Linux, the right to use `/dev/kvm`, and a time-stamp counter that Linux finds steady ([clocks](limits.md#the-hosts-clock)). Windows 11 [as a trial](windows.md) |
| A whole system on arm64 | Linux with `/dev/kvm`, and QEMU ([arm64-host](arm64-host/README.md)) |

A virtual machine on x86-64 takes an Intel Core of the 5th generation or later, or an AMD Zen. A Pentium, Celeron or Atom will do only if it has
the same instructions, AVX2 among them, which many of them don't.

On AMD's CPUs Rootstock needs one thing that AMD doesn't promise: that 8 bytes anywhere inside 16 aligned ones are read and written at once. Zen 3 and
Zen 4 did so in every test, and QEMU tests a CPU that nobody has tried before it starts ([qemu.md](qemu.md#can-this-pc-run-it)).

## CPUs

| CPU | What has run there |
|---|---|
| AMD Zen 4 | Every test, Linux, macOS 26 and 27. macOS 14.6.1 and 15.6.1: installed or started, a few programs, shut down and started again |
| AMD Zen 3 (EPYC 7763) | Every test that starts virtual machines, small Linux systems among them, inside a cloud host's own virtual machine |
| AMD Zen 3 (Ryzen 7 5700X) | macOS 27.3.1 for an hour, on beta.5.1, as [a user reported](https://github.com/steelbrain/rootstock/issues/3) |
| AMD Zen 4 (Ryzen 5 7600) under Windows 11 | macOS 27.3.1 for 95 minutes, on beta.6, as [a contributor reported](https://github.com/steelbrain/qemu-reims-vgpu/pull/38) |
| Intel Core, 13th generation | Every test, Linux, macOS 26 and 27. macOS 14.6.1: started, a few programs, shut down |
| Intel Core, 10th generation (i7-10700) | macOS 27.3.1 for 105 minutes, on beta.7, with Linux 7.4 |
| Intel Core, 8th generation (i7-8700B) | macOS 27.3 and a small Linux, under Windows 11 only |
| Intel Core Ultra 9 | Programs in a process. No virtual machine |
| ARM Cortex-A72 (Raspberry Pi 4) | The arm64 tests, and Linux with every pointer signed |

Other CPUs may work or not: nobody has tried.

## Guests

| Guest | On x86-64 | On plain arm64 |
|---|---|---|
| Programs for Linux, static | In a process, on Linux and macOS: SQLite, Python, Lua, a C compiler and [others](../crates/run-user/README.md) | In a process, on Linux, with every pointer signed too |
| Linux | With KVM. [Which kernels start](../crates/run-vm/README.md#linux-from-a-distribution) | With KVM and QEMU |
| macOS for Apple silicon, 14, 15, 26 and 27 | To its desktop, with KVM and [reims-vgpu](https://github.com/steelbrain/reims-vgpu)'s QEMU. On Windows 11 as a trial | Not tried |

Other systems for arm64 may run or not: nobody has tried.
