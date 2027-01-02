# Rootstock in QEMU and reims-ctl

The [monitor](../crates/monitor) needs a program that makes the virtual machine and has its devices. For macOS that
is QEMU, with an accelerator named `rootstock`. The accelerator isn't in this repository, as QEMU's license is the GPL.
It is part of [reims-vgpu's QEMU](https://github.com/steelbrain/qemu-reims-vgpu), branch `steelbrain/reims-vgpu-v11.2.0`.
[reims-vgpu](https://github.com/steelbrain/reims-vgpu) also draws macOS's desktop on the PC's graphics card, and its
program `reims-ctl` downloads macOS from Apple, makes the virtual machine and starts it.

## What QEMU takes from us

- **`accel/rootstock/monitor_abi.h`**, a copy of [`crates/abi/include/monitor_abi.h`](../crates/abi/include/monitor_abi.h), byte for
  byte. It is written by hand, not generated; [a test](../crates/abi/tests/header.rs) holds its numbers and fields to those of the Rust file. Its
  license is `GPL-2.0-or-later OR LGPL-3.0-or-later`.
- Nothing else. No library of ours is linked, and the build needs no Rust and none of our tools. Without `--enable-rootstock`,
  which is the default, not even the header is compiled.
- **`rootstock.bin`**, the monitor, is read when QEMU starts. It is a program of its own that runs inside the virtual machine, under the
  same license as this repository. It is built with Rust, here.

## The monitor

Each [release](https://github.com/steelbrain/rootstock/releases) has it built, as `monitor/monitor.bin` in the archive for x86_64. To build it yourself:

[rustup](https://rustup.rs) installs the Rust that `rust-toolchain.toml` names.

```sh
git clone https://github.com/steelbrain/rootstock
cd rootstock
cargo build --profile dist -p monitor --target x86_64-unknown-none
cargo run -p run-vm --example flat target/x86_64-unknown-none/dist/monitor rootstock.bin
cd ..
```

QEMU looks for `rootstock.bin` beside its firmware (`share/qemu`), or takes the file that `monitor=` names.

## Linux, in QEMU alone

On Debian 13:

```sh
sudo apt-get install -y git curl build-essential pkg-config ninja-build python3-venv flex bison \
  libglib2.0-dev libslirp-dev
git clone --depth 1 --branch steelbrain/reims-vgpu-v11.2.0 https://github.com/steelbrain/qemu-reims-vgpu
mkdir qemu-build
cd qemu-build
../qemu-reims-vgpu/configure --target-list=aarch64-softmmu --enable-rootstock --enable-slirp \
  --disable-docs
ninja qemu-system-aarch64
cd ..
```

[run-vm's README](../crates/run-vm/README.md#linux-from-a-distribution) says which kernels start. Alpine's for the Raspberry Pi is one of the faster ones, as it uses fewer than 48
bits of address:

```sh
curl -O https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/aarch64/netboot/vmlinuz-rpi
curl -O https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/aarch64/netboot/initramfs-rpi
```

```sh
qemu-build/qemu-system-aarch64 -M virt -accel rootstock,monitor=rootstock/rootstock.bin \
  -smp 4 -m 1G -nographic -kernel vmlinuz-rpi -initrd initramfs-rpi -append "console=ttyAMA0"
```

It ends in a shell, as there is no disk that Alpine could go on from. `Ctrl-A` and then `X` ends QEMU.

## Can this PC run it?

```sh
qemu-build/qemu-system-aarch64 -machine none -nodefaults -display none \
  -accel rootstock,monitor=rootstock/rootstock.bin,check=27.3
```

It says so in one sentence on its standard output, starts nothing, and ends with:

| Code | When |
|---|---|
| 0 | It can. A CPU that nobody has tried is tested first, which takes a second |
| 1 | It can't. The sentence says why: no KVM, no right to open `/dev/kvm`, something that KVM or the CPU lacks, a CPU that failed the test, a clock that isn't steady, no monitor, or one of another version |
| 2 | All that is needed is there, but nobody has tried that macOS, or the CPU could not be tested, as QEMU may use only one processor |

`check=on` leaves the macOS out. `check=abi` only compares the monitor's file with QEMU and needs no KVM, for a machine that
builds the two. The CPUs that count as tried are in QEMU's `cpu_was_tried()`. They are those in [tested.md](tested.md#cpus) on which all three forms of `cargo xtask vm` have passed five times in a row.

The test is about what no feature bit tells: whether another processor ever sees one half of a value without the other. ARM promises whole ones in cases where Intel and AMD
promise nothing in writing: 8 bytes at any place within 16, and pairs of 8 at multiples of 8. Two threads write and read such values, over the ends of cache lines and pages too, and
a value that has to be seen torn shows that the test can see it. It can find a CPU that fails; it is no proof for one that passes.

## What a program that starts macOS has to do

`reims-ctl` starts macOS on the `vmapple` machine. What differs there with Rootstock from KVM on an arm64 PC:

| What | Why |
|---|---|
| `-accel rootstock,store=FILE`, FILE in the virtual machine's folder | Translated code is kept there for the next start. Without `store=` the file is named by the machine's uuid and lies in `~/.cache/rootstock`, where nobody deletes it with the machine |
| no `-cpu` | The CPU is the monitor's own |
| RAM as with KVM: shared, taken whole before the start | The accelerator adds nothing to it. Large pages are QEMU's business, for the guest's RAM and for the monitor's |
| no holds of the pointer | The accelerator sets `move-hold-us=4000` of `usb-vmapple-tablet` itself. A value on the command line would win over it |
| sound devices as with KVM | TCG has none for macOS |
| macOS's memory kept out of a swap on a disk (`MemorySwapMax=0` on the scope that QEMU runs in). `reims-ctl` doesn't do this yet, on 29 December 2026 | Where the PC writes macOS's memory into a swap, all of macOS stands still until it is read back. Only where there is a swap on a disk: one in compressed memory (zram) is quick. And only where the PC has 9 GiB beside macOS's memory, or Linux may end macOS for want of memory |
| the monitor's file beside the QEMU of its build | A suspended macOS surely goes on only with both files of its start, so an update must not replace one of them alone |

**vCPUs.** One for each core, 8 at most: a vCPU that shares its core with another gets much less done, and QEMU and the graphics need
threads as well. On an idle Zen 4 with 8 cores and 16 threads, macOS 26's desktop was there after 22.5 s with 8 vCPUs and 32.4 with 4, one start each. On Intel's CPUs with two kinds of cores, the number of fast ones, 6 at least: on
a CPU with 6 fast and 8 small ones, fewer pictures came late in drags with 6 than with 8 or 10. With 4 cores and 8 threads it is 4. Fewer than 4 cores, and Intel's with fewer than 6 fast
ones, nobody has measured.

**Memory.** The monitor's own memory is not part of macOS's. The accelerator chooses how much that may be, from what the PC has beside macOS's, so nothing has to be passed. The monitor takes
it as it needs it: 1.7 to 2.5 GiB when the desktop is there, 3.3 after 47 minutes with many programs. It is not given back while macOS runs. The graphics took 0.6 GiB more, and QEMU itself about 0.2. So a start needs about 4.8 GiB
beside macOS's memory. That is worth a warning, not a refusal, as most of it is only needed after a while.

The monitor may use half of what the PC has beside macOS's memory, 4,064 MiB at most. With too little of it translated code has to go to make room, and is made again: with 6 GiB for macOS
and 1.5 for the monitor, Chrome's window came 4.7 s after the order when Chrome was opened for the second and the third time, and after 2.3 and 2.4 s where the monitor had 3.4 GiB (two PCs
with Zen 4 CPUs, monitors with counters, one start each, 2 January 2027).

`reims-ctl` leaves 4 GiB for the monitor and gives a new macOS half of what the PC has beside that, but 4 GiB at least and 16 at most.
Nobody has shown a gain by more than 8.

**Files.** The translation file is sparse: it says 64 GiB, or a tenth of what the disk has free, and takes what was written, some GiB. What a version leaves in it, the second after that gives back to the disk. It belongs into no backup, copy or report. Whoever
starts the machine may delete it while the machine is off, and the next start is slower.

Nobody has to delete it after an update, of the guest or of Rootstock. Translated code is used only if the instructions it was made from
are the ones in the guest's memory now, by their SHA-256 digest, and only by a monitor with the same translator and settings as the one
that made it. `ls -l` shows the file's limit, `du -h` what it takes. [interfaces/translation-file.md](interfaces/translation-file.md) has its form, in section 7.

QEMU only names files of `~/.cache/rootstock` that no start has used for 60 days, and deletes nothing.

Not for others are QEMU's options that begin with `x-`, and the environment variables of our own test scripts. `ROOTSTOCK_STORE`, a directory for files without `store=`, is for our tests too.

## Suspending

A suspended macOS goes on with its disks as they were, and surely with the monitor and the QEMU of its start: keep both for it, as `reims-ctl` does. Another monitor or QEMU may take the state, if the form is the same. Not every pair is tested, and an
update may change the form. A state of Rootstock's can't be loaded by TCG, nor one of TCG's by Rootstock: QEMU says so, ends with code 1 before anything of macOS has run, and leaves the
state's file as it was. So a macOS that was suspended under one goes on under it, or is started anew.

**What doesn't fit is refused while the state is loaded**, before anything has changed. The state and the disks stay as they were, and `query-migrate` has the reason in one sentence: another number of vCPUs, another size of
memory, a disk that has changed since, a form of the state that this monitor doesn't know, or damage in what the monitor saved. For what only the monitor knows, QEMU starts it once to look, which takes some milliseconds. Both have
to know that way: `MONITOR_LOOKS` in `monitor_abi.h`. If one of them is older, the monitor refuses at `cont`, when the disks are marked as used and the state is lost.

**What shows only at `cont`:** that a disk can't be marked as used, or that the state's file was cut short and reads as zeros behind that. QEMU ends then, and the state can still be used. If the monitor itself fails later in the
start, it can't.

**Who copies a virtual machine's folder** while macOS is suspended has to keep the times of the files, as `cp -a` does. A disk with another time counts as changed, and the state is refused. The monitor's part of a state fits
another PC too, also with a CPU that can do less, as macOS is told what Rootstock has and not what the CPU has. Nobody has tried that with macOS, whose graphics card is in the state as well. A CPU with addresses of fewer than 41
bits, by `address sizes` in `/proc/cpuinfo`, refuses the state of a PC with more, and the other way round.

## Versions

The memory that the monitor and QEMU share has a version: `VERSION` in [`crates/abi`](../crates/abi/src/lib.rs), `MONITOR_VERSION` in QEMU. The two
must be the same number, which is 8 now. Take both from about the same time all the same. Where something doesn't fit, QEMU ends as it starts, with one of these sentences:

```
the monitor 'rootstock.bin' speaks version 7 of the interface, and this QEMU version 8: take both from the same time
the monitor 'rootstock.bin' was not found
'rootstock.bin' is not a Rootstock monitor
```

## A macOS that was made without Rootstock

Nothing of the accelerator is on macOS's disk, so there is nothing to convert. What we have seen, with the machines that `reims-ctl` made:

- A macOS 27.3 that was installed and last run on a Mac starts on Rootstock, and so do copies of it. macOS 26.6.2 starts too.
- A macOS 27.3 that was restored from Apple's file by `reims-ctl` and never run before makes its first start on Rootstock, restarts by itself and shows its first questions.
- `reims-ctl upgrade` took a macOS 15.6.1 to 27.3.1 in 15 minutes. We saw the login window of both, and the desktop of neither.

What nobody has tried:

- a macOS that last ran under TCG on the same PC. We know of nothing that speaks against it;
- updating macOS from inside;
- macOS 14 and older.
