# Rootstock

Rootstock is a general-purpose way to run arm64 and arm64e software on CPUs that can't run it by themselves. It takes single
programs and whole operating systems, kernel included, and leaves them unchanged.

- **arm64 and arm64e on x86-64.** It translates ARM code to x86-64 code. A program runs in an ordinary process. A system runs
  in a KVM virtual machine, on the CPU's own page tables.
- **arm64e on plain arm64.** Many ARM CPUs lack what arm64e code uses, such as pointer authentication and the newer atomic
  instructions. The code runs on the CPU as it is, and only the instructions that the CPU can't do are replaced.

**Rootstock is in beta.** It changes daily, and any release may change any interface: [CHANGELOG.md](CHANGELOG.md) says which.

## What it can run

For example:

- a static arm64 Linux program on an x86-64 PC, as a command: SQLite, Python, Lua, a C compiler
- arm64 Linux in a virtual machine on an x86-64 PC
- arm64e macOS, 14, 15, 26 and 27, in a virtual machine on an x86-64 PC, to its desktop
- programs with every pointer signed, as arm64e has them, on a Raspberry Pi 4, whose CPU knows no such instructions, in a process or
  in a Linux virtual machine

| | On x86-64 | On plain arm64 |
|---|---|---|
| Programs for Linux | In a process, on Linux and macOS | In a process, on Linux |
| Linux | With KVM | With KVM and QEMU |
| macOS for Apple silicon | With KVM and reims-vgpu's QEMU ([below](#macos)). On Windows 11 as a trial, on Intel CPUs | Not tried |

Other systems for arm64 may run or not: nobody has tried.

It is tested on these CPUs:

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

On AMD's CPUs Rootstock needs one thing that AMD doesn't promise: that 8 bytes anywhere inside 16 aligned ones are read and written
at once. Zen 3 and Zen 4 did so in every test.

A virtual machine on x86-64 needs an Intel Core of the 5th generation or later, or an AMD Zen. A Pentium, Celeron or Atom will do
only if it has the same instructions, AVX2 among them, which many of them don't. It also needs Linux on the host, the right to use
`/dev/kvm`, and a time-stamp counter that Linux finds steady ([known limits](#known-limits)).

## How fast it is

Ten real programs in a Linux virtual machine on a Zen 4, built for arm64, run at 58 % (Python) to 108 % (SHA-256) of
the speed of the same programs built for x86-64 and run on the host: 80 % in the middle. That is a second start, which finds its translated
code in a file; a first start reaches 74 %. Compilers and
browsers do worse: Go's compiler and a JavaScript engine run at about half of the host's speed. So do builds that start
many short programs, beside an x86-64 guest ([all numbers, with their dates](docs/plan.md#how-fast-whole-programs-are-for-m7)).

On a Raspberry Pi 4, programs with every pointer signed run at 80 % to 98 % of the speed of the same programs built for
that CPU. Programs that mostly make system calls or start others run at 30 % to 67 %
([table](docs/arm64-host.md#how-fast-it-is)).

## Known limits

- **Pointers aren't protected.** Signing a pointer leaves it as it is, and checking one never fails. We chose speed. So a
  guest has less protection against its own bugs than on a CPU that checks them. In macOS, System Integrity Protection stays on.
- On x86-64 the guest's kernel can write to the monitor's memory. The host is out of reach: its border is the virtual
  machine's.
- On an Intel CPU with the fault called Meltdown, a program in the guest may be able to read the memory of the guest's
  kernel and of the monitor, which are both inside the virtual machine. It can't reach the host's memory this way. The
  monitor's log says so unless the CPU reports that it is free of it.
- On x86-64 a guest whose kernel uses 48 bits of address runs slower than one with 47 or fewer: 17 programs took 5.0 % more in the middle and
  19 % at most. Many distributions build their standard arm64 kernel so. `run-vm` starts them ([which ones](crates/run-vm/README.md#linux-from-a-distribution));
  reims-vgpu's QEMU starts them too, in its version of 30 December 2026 or a later one.
- With such a kernel about one start in 128 of a program built with Go 1.26 or later is hundreds of times slower than the others, and may seem to hang. Go
  chooses by chance where a program's memory lies, and two of the 256 places that it may get belong to the kernel on an x86-64 CPU, so each access there is
  done by hand. Go's compiler, which took about 1 s for a small package, hadn't ended after 10 minutes in such a start. End the program and start it
  again: it is most likely fast then. Programs built with an older Go, and guests with 47 bits or fewer, macOS among them, don't have this. It is being mended.
- When other programs keep the PC busy, the guest waits noticeably for its turn.
- Up to 0.1.0-beta.6: on Windows, while other programs use every core of the PC, macOS can stand still, for minutes, as it starts. Fewer virtual processors help, about a third of the PC's
  threads. 0.1.0-beta.7 has a cure, with which macOS came to its desktop in both of two starts beside 12 busy programs.
- In a virtual machine that is itself a guest, as at cloud providers, the system may stall for moments and could, rarely, run wrong: on one such host, interrupts
  that go to several virtual processors at once seemed to arrive late or not at all.
- With a program such as Chrome open, dragging and scrolling in macOS can stutter, more so with more virtual processors than the CPU has fast cores. When a
  large program is started for the first time, all of macOS can stand still for a moment.
- Debuggers in a guest have watchpoints (`watch` in gdb), but a program is slow while it uses memory near a watched address: each access to the same page of memory is done by hand.
  On arm64 hosts they have neither watchpoints nor single steps. All of it was tried in Linux, not in macOS.
- In macOS, programs for Intel Macs don't run, as they need Rosetta.
- The host's time-stamp counter has to be steady. Where Linux keeps time by something else, as on some laptops, the
  monitor refuses to start and says so.
- On Windows 11 it is a trial: macOS 27 was started there on two PCs, one with an Intel CPU and one with an AMD CPU. A virtual machine can't be
  suspended to disk there yet: [docs/windows.md](docs/windows.md).

[docs/plan.md](docs/plan.md#6-known-differences-from-an-arm-cpu) lists all that differs from an ARM CPU.

## Releases

[The releases](https://github.com/steelbrain/rootstock/releases) have an archive for x86-64 Linux and one for arm64 Linux. In each there are `run-user`, which
runs a static arm64 Linux program as a command, and the monitor, which runs a whole system in a virtual machine. `run-user` needs nothing else, on any
distribution:

```sh
tar xzf rootstock-*-x86_64.tar.gz
rootstock-*-x86_64/bin/run-user PROGRAM [ARGS...]
```

The monitor is loaded by the program that starts the virtual machine. For x86-64 that is reims-vgpu's QEMU ([below](#macos)), or, for a Linux on your
terminal, `bin/linux` in the same archive. [crates/run-vm](crates/run-vm/README.md#linux-from-a-distribution) says which kernels start and where to get one.

Beside the versions there is a nightly of each day with a change, which stays for two weeks, and a weekly, which stays for good. Each comes with its complete
source.

## Try it from source

You need a C compiler, whose linker is used, and [rustup](https://rustup.rs), which installs the toolchain that `rust-toolchain.toml` names.

Build a program for arm64 Linux in the clone's directory, and run it on x86-64 Linux:

```sh
echo 'fn main() { println!("hello from {}", std::env::consts::ARCH) }' > hello.rs
rustc --target aarch64-unknown-linux-musl -C linker=rust-lld hello.rs
cargo run --release -p run-user -- ./hello
```

It prints `hello from aarch64`. Any other static arm64 Linux program runs the same way, and x86-64 macOS and arm64 Linux are hosts as well:

```sh
cargo run --release -p run-user -- PROGRAM [ARGS...]
```

[crates/run-user](crates/run-user/README.md) says what such a program can and can't do, and how a whole set of real programs is built and compared
with an ARM CPU.

Start Alpine Linux for arm64 in a virtual machine, on an x86-64 Linux host whose `/dev/kvm` you may use:

```sh
curl -O https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/aarch64/netboot/vmlinuz-rpi
curl -O https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/aarch64/netboot/initramfs-rpi
cargo run --release -p run-vm --example linux -- vmlinuz-rpi initramfs-rpi --append quiet
```

Its console is on your terminal, and after some five seconds it gives a shell. There `uname -m` says `aarch64`, `poweroff -f` switches it off, and Ctrl-] ends it
at any time. The machine has no disk and no network. [crates/run-vm](crates/run-vm/README.md#linux-from-a-distribution) says which other kernels
start. On an arm64 host it goes by QEMU: [crates/monitor-arm64](crates/monitor-arm64/README.md).

### macOS

[reims-vgpu](https://github.com/steelbrain/reims-vgpu) runs macOS on Rootstock, on x86-64 Linux with `/dev/kvm`. Its program `reims-ctl` downloads
macOS from Apple, makes the virtual machine and starts it, with the desktop drawn by the PC's graphics card. `reims-ctl doctor` says whether your
PC and your version of it can use Rootstock. Where they can't, QEMU emulates the CPU by itself, which is much slower.

Of reims-vgpu's own [releases](https://github.com/steelbrain/reims-vgpu/releases) the nightly builds for Linux on x86-64 have Rootstock in them, since that of 30 December 2026. Those for Windows have
it from that of 31 December on, and use it on Intel CPUs. Building it
[from source](https://github.com/steelbrain/reims-vgpu/blob/master/docs/install-from-source.md) brings Rootstock along too. Its
[install page](https://github.com/steelbrain/reims-vgpu/blob/master/docs/install.md) says what else it needs, Linux 7.2 or later among it.

The accelerator that connects QEMU with Rootstock is part of reims-vgpu's QEMU. [docs/qemu.md](docs/qemu.md) says how to build and start it by hand.

Rootstock has no connection with Apple and contains none of its code. You bring your own macOS, and Apple's license says
where it may run.

## Working on it

```sh
git config filter.lockfile.clean scripts/clean-lockfile   # once in a clone
cargo xtask check                                         # format, lints, docs and every test
```

This needs [cargo-nextest](https://nexte.st) as well. `cargo xtask vm` runs the tests in virtual machines, on Linux with `/dev/kvm`.

- [CHANGELOG.md](CHANGELOG.md): what each release brought
- [docs/plan.md](docs/plan.md): what is built, what is proven, and what is open
- [docs/measurements.md](docs/measurements.md): what was measured and tried, also what didn't work
- [docs/interfaces.md](docs/interfaces.md): how the parts meet, and the rules that keep the translation correct
- [docs/arm64-host.md](docs/arm64-host.md): how it works on an arm64 host
- [AGENTS.md](AGENTS.md): the rules for changing the code, for people and AI agents alike
- Each crate in [crates/](crates) has a README of its own

A bug report helps most with the CPU's name, the command, and the monitor's whole log. Please don't attach memory dumps or
translation files of macOS: they hold Apple's code.

## License

GPL-2.0-or-later OR LGPL-3.0-or-later, at your choice: see [LICENSE](LICENSE).

`spec/a64.tsv`, `crates/a64/src/names.rs` and the names of encodings in `crates/a64-tests/answers` are from
Arm's machine-readable architecture, which is BSD-3-Clause. Its notice, [spec/LICENSE-ARM](spec/LICENSE-ARM), goes with every copy, compiled
ones included.
