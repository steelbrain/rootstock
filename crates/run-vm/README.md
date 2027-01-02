# run-vm

A small virtual machine that starts the [monitor](../monitor), without QEMU: memory, vCPUs, a serial port and interrupt
lines. The monitor's tests run in it.

```rust
let mut machine = Machine::new(flat(&elf)?);
machine.cpus = 4;
let outcome = machine.run()?;       // how it ended, its log, and how long it took
```

Every run ends: the machine is stopped once `limit` has passed. The time doesn't count for which the host had no CPU for
a vCPU, but only so far that no run takes ten times its limit. It keeps to [`abi`](../abi) and offers nothing beyond
it, so what works here is what QEMU has to provide as well.

On hosts whose CPU can send interrupts from one vCPU to another without KVM, AMD's with AVIC and Intel's with IPI virtualization, it has KVM switch that off for its
machine, as our QEMU does: so the tests run as users do. What a test that fell says of the vCPUs says too whether it had to.

It also starts ARM systems. A flat program goes into `load`, with its first instruction in `arm_entry`. A Linux kernel
(`Linux`, `Machine::boot`) is placed as arm64's boot protocol asks, with a device tree of this machine and an archive of
first programs. `Machine::listen` hears each line of the serial port, and `Control::send` types into it.

## Linux from a distribution

`examples/linux.rs` starts an arm64 Linux on an x86-64 Linux host with `/dev/kvm`, with its serial port on your terminal. It builds the
monitor first, but as `bin/linux` of a release it takes the one of the same archive. It ends when Linux switches itself off, or at once by Ctrl-]. Alpine's kernel and first programs, as they come:

```sh
curl -O https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/aarch64/netboot/vmlinuz-rpi
curl -O https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/aarch64/netboot/initramfs-rpi
cargo run --release -p run-vm --example linux -- vmlinuz-rpi initramfs-rpi --append quiet
```

With a [release](https://github.com/steelbrain/rootstock/releases) in place of the source the last line is `rootstock-*-x86_64/bin/linux vmlinuz-rpi initramfs-rpi --append quiet`.

It looks for Alpine's disk for five seconds, says "Mounting boot media failed" as there is none, and gives a shell. `poweroff -f` ends it. The machine has no
disk and no network.

After the kernel and the archive with its first programs come `--cpus N` (2), `--memory MIB` (1024), `--append WORDS` for the
kernel's command line, and `--store FILE`, in which translated code is kept for the next start. That file holds the system's code in
another form. `--place NUMBER` is what the kernel chooses by where it lies (KASLR), and 0 has it at the place it was built for. Without it the number is random, and the program says which.

**Which kernels start.** A kernel's own addresses may have 48 bits, as those of most distributions' standard kernels have. With 47 or fewer programs run
faster ([docs/limits.md](../../docs/limits.md#linux-kernels-with-48-bits-of-address-on-x86-64)). One with 16 KiB pages that is built for 52 bits uses 47. It is `CONFIG_ARM64_VA_BITS` in a kernel's configuration:

| Kernel | Pages, bits | |
|---|---|---|
| Alpine `vmlinuz-rpi`, 6.18.68 | 4 KiB, 39 | starts |
| Debian 13 `linux-image-*-arm64-16k`, 6.12.117 | 16 KiB, 52 | starts |
| Debian 13 `linux-image-*-arm64`, 6.12.117, the standard one, and its installer's | 4 KiB, 48 | starts |
| Alpine `vmlinuz-virt` and `vmlinuz-lts`, 7.3.9; Ubuntu 26.04 `vmlinuz-generic`, 7.0; Fedora 45, 7.2.11; OpenWrt 25.12.7, 6.12.122 | 4 KiB, 48 | starts |
| Any with pages of 64 KiB, as Fedora's and Red Hat's `64k` | 64 KiB | doesn't start: the virtual CPU has no such pages, and says so |

Each of them started a shell and ran the small programs of `cargo xtask vm`, OpenWrt's all but the one that needs `/dev/urandom`, which it doesn't make by itself. With Debian's standard kernel a whole system is set up once a week
as well, by its own packages: [scripts/debian](../../scripts/debian/build.sh).

The file has to be a flat `Image`; `file` calls that a "Linux kernel ARM64 boot executable Image". Alpine's `vmlinuz-rpi` is one, and so is Debian's
inside its package: `ar p linux-image-*-arm64*.deb data.tar.xz | tar xJ --wildcards './boot/*'`. One with `.gz` behind its name has to go through `gunzip`. Alpine's others
and Fedora's unpack themselves by EFI, which isn't there. Bytes 8 to 15 of such a file say where the packed kernel begins and how long it is, and bytes 24 on by what it is packed, `gzip` for Alpine's and `zstd` for Fedora's:

```sh
at=$(od -An -tu4 -j8 -N4 vmlinuz-virt) length=$(od -An -tu4 -j12 -N4 vmlinuz-virt)
tail -c +$((at + 1)) vmlinuz-virt | head -c $((length)) | gunzip > Image    # Fedora's: zstd -d
```

Ubuntu's `vmlinuz-generic` has such a file inside: `llvm-objcopy --dump-section .linux=vmlinuz vmlinuz-generic` takes it out, and `zstd -d` is for it too.

## Tests

They need Linux on x86-64 with `/dev/kvm`, and a monitor built with its self-tests, so `cargo xtask check` skips them:

```sh
cargo xtask vm                  # all of them
cargo xtask vm code_of_both     # those with this in their names
cargo xtask vm --part 1/4       # the first of four shares of all, for as many machines side by side
```

All of them also run the machinery's tests and the ARM programs on a second monitor beside the first, built as users get it: each
start ends with a look at how much of every stack was used, and the compiler inlines other functions there.
One program runs on a third, the very file that users get, without self-tests, and has what macOS's machines have: the firmware's
memory, macOS's plan of registers, a translation file, and no vCPU of the monitor's own.

`tests/guests.rs` runs the ARM programs of [`bare`](../bare) and compares with a real chip's answers. The monitor keeps other ARM
registers in the CPU's own for macOS than for Linux, and more of them with AVX-512. Those programs run with macOS's, as users have them, and by
`cargo xtask vm --checks` with macOS's on a CPU without AVX-512, with Linux's, and some of them in a [wide machine](../../docs/interfaces/wide-machines.md) too, whose kernel has 48 bits of address. They run in parts, and by a part's number they
also have other things that users have: a CPU without AVX-512, one without PCID and SHA too, a translation file, no vCPU of the monitor's own. With
`ROOTSTOCK_LINUX` naming a directory with `Image-*` kernels and an `initramfs.cpio`, it starts these too: once until
their own tests have run, on 1 vCPU, and to a shell on 1 and on 4, or both on each number that `ROOTSTOCK_LINUX_CPUS`
lists (`1,4`). Without it, or if it is empty, the tests whose names begin with `linux_` are left out, and the last line of `cargo xtask vm` says so. On 4 vCPUs Linux has its memory
from 4 GiB on, as macOS has, and the monitor 1 GiB. No kernel
is part of this repository: `scripts/linux/build.sh DIRECTORY` makes three small ones and their archive, in some fifteen minutes, from what kernel.org and
Debian publish. What a kernel needs built in: PL011, GICv3, the
architected timer, PSCI, and an initramfs. The archive's last
line on the console is to be `guest: all is well`, and then the machine is switched off. With `guest.shell` on the
kernel's command line it is to say `guest: shell`, give the console to a shell, and switch off when that ends.
`ROOTSTOCK_LINUX_STARTS=100 cargo xtask vm to_a_shell --no-capture` starts each kernel so often, types a command every
time, and tells how long the answer took and what a start that failed had said. Each machine has a limit, which leaves out the
time that the host had no CPU for its vCPUs. nextest ends a test after 10 minutes.

`Machine::suspend` stops a machine for good after a while, and `Machine::from` has another go on from what
`Outcome::saved` has of it, or with `Machine::looks_only` only tells whether it could; `Saved::send` types something meanwhile. `cargo xtask vm suspended` does that to the programs of `bare`, and to Linux, at random moments. `HOPS=100` says
about how often for each, over its whole run, `HOPS_SEED` at which moments, `BARE_ONLY=order` for which program.

Whether a machine that a released monitor has suspended goes on in this one: `ROOTSTOCK_BEFORE` names the monitor that each machine begins in.

```sh
git worktree add --detach ../before v0.1.0-beta.5.1 &&
(cd ../before && cargo build --profile dist --locked -p monitor --target x86_64-unknown-none --features selftest) &&
ROOTSTOCK_BEFORE=$PWD/../before/target/x86_64-unknown-none/dist/monitor cargo xtask vm suspended
```

It has to be built with `selftest`, as `cargo xtask vm` builds this one. The file of a release isn't: while the host has CPUs to spare, its waits for a lock's
kick end early, which the program `kicked` calls wrong. Those of `suspended` that start Linux read the translation file too, and fail if the older monitor gave it
another form, has another translator (a change to `el1` makes it one) or knows less of a kernel's kind: units come again then, and nothing else is wrong.

With `Machine::store`, or `ROOTSTOCK_STORE=DIRECTORY` for the tests of a kernel, translated code is kept in a file, and
the next start with it takes its code from there.

`cargo run -p run-vm --example device-tree 1 256 "console=ttyAMA0" > tree.dtb` writes the device tree, with which the
same kernel starts in QEMU's `virt` machine.

`cargo run --release -p run-vm --example jumps` says what a call through a register costs in ring 0 of a machine on this
host, against a direct one and against a process. On Zen 4 it is 30 cycles in ring 0 against 8 for a direct one, as the
CPU doesn't act on its guess there, and in a process both cost the same.

`cargo run --release -p run-vm --example exits` says what an access to a device costs in ring 0 of such a machine: the
part of `cargo xtask case device` that isn't the monitor's.

`cargo run -p run-vm --example flat ELF FILE` writes the flat file that QEMU loads from the monitor as the linker made it:
[docs/qemu.md](../../docs/qemu.md).

`examples/disk.rs` starts QEMU with a disk and the reads of [`disk`](../disk): `cargo xtask disk`.

The same tests in QEMU, on its `virt` board, with a `qemu-system-aarch64` that has the Rootstock accelerator:

```sh
ROOTSTOCK_QEMU=PROGRAM cargo xtask vm
```

There QEMU itself puts Linux into memory, with a device tree of all its devices. `Machine::suspend` has QEMU write
its machine to a file, and `Machine::from` has a new QEMU go on from there, as a user's does. What `Machine` can't ask of QEMU is refused, not left out in
silence: `virt` has no AES engine, for one.

So each test says whether it runs there, at the end of the reason that `#[ignore]` or `in_parts!` gives: `; in QEMU too`, or
`; not in QEMU: ` and why. The second kind is left out where `ROOTSTOCK_QEMU` is set, and the output says how many those are. `cargo xtask check`
fails for a test that says neither. Users run QEMU, so prefer the first: a part of a test that QEMU can't have may be left out by itself.

### On Windows

`Machine` also runs under the Windows Hypervisor Platform, a feature of Windows that has to be on. It has what the monitor's own tests and
the programs of `bare` need: no Linux, no translation file, no suspending. The monitor and the programs are built as for Linux, and the same tests take
them from the environment. In Git Bash, which comes with Git for Windows:

```sh
export RUSTC_WRAPPER=    # else cargo starts scripts/rustc-wrapper, which is for a Unix shell
cargo build --release -p monitor --features selftest --target x86_64-unknown-none
cargo build --release -p bare --target aarch64-unknown-none-softfloat
export ROOTSTOCK_MONITOR=$PWD/target/x86_64-unknown-none/release/monitor
export ROOTSTOCK_BARE=$PWD/target/aarch64-unknown-none-softfloat/release/bare
cargo test -p run-vm --test machinery -- --ignored --test-threads=1
BARE_ONLY=exclusives cargo test -p run-vm --test windows -- --ignored
```

Without `BARE_ONLY` the last one runs all programs, in under a minute. Virtualization has to be on in the PC's firmware as well. Where other programs keep all CPUs busy, a test may fail for
want of time: run it once more by itself, with its name at the end of the command. The tests with 16 and 20 vCPUs pass on a PC with 12 threads, and ran out of time on Windows Server with 4. Rust needs a linker for programs of Windows, and rustup's installer offers Microsoft's. These commands were
tried in a fresh clone with the toolchain `x86_64-pc-windows-gnullvm`, which has clang's, and GitHub runs them with rustup's usual one, `x86_64-pc-windows-msvc`.

What has passed there: [docs/windows.md](../../docs/windows.md).

## Where things are

- `src/machine.rs`: the machine, its calls and its serial port. `src/kvm.rs`: KVM's interface.
- `src/windows.rs`: the machine on Windows. `src/whp.rs`: the interface of its hypervisor. `src/mov.rs`: which access an instruction makes to a device,
  as nobody says it there.
- `src/start.rs`: what is in the monitor's memory at its first instruction. `src/calls.rs`: what its calls, its log and the end mean.
- `src/linux.rs`: where a kernel goes. `src/tree.rs`: the device tree. `src/serial.rs`: the PL011. `src/places.rs`: where
  devices are.
- `src/qemu.rs`: the same machine in QEMU.
- `src/image.rs`: `flat`, which makes the monitor's flat file from the linker's ELF file.
- `tests/machinery.rs`: the monitor's own tests. `tests/guests.rs`: ARM guests. `tests/windows.rs`: the programs of `bare` on Windows.
  `tests/judge`: how such a program's answers are compared with a real chip's. `tests/counters`: whether the counters of the host's own CPUs are
  in step.
