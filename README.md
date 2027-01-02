# Rootstock

Rootstock runs arm64 and arm64e software, unmodified, on CPUs that can't run it by themselves. It takes single programs and whole operating systems,
kernel included.

- **arm64 and arm64e on x86-64.** It translates ARM code to x86-64 code. A program runs in an ordinary process. A system runs in a KVM virtual machine, on
  the CPU's own page tables.
- **arm64e on plain arm64.** Many ARM CPUs lack what arm64e code uses, such as pointer authentication and the newer atomic instructions. The code runs on
  the CPU as it is, and only the instructions that the CPU can't do are replaced.

**Rootstock is in beta.** It changes daily, and any release may change any interface.

## What it can run

| | On x86-64 | On plain arm64 |
|---|---|---|
| Programs for Linux | In a process, on Linux and macOS | In a process, on Linux |
| Linux | With KVM | With KVM and QEMU |
| macOS for Apple silicon, 14, 15, 26 and 27 | With KVM and reims-vgpu's QEMU ([below](#macos)). On Windows 11 as a trial | Not tried |

On x86-64 a virtual machine needs an Intel Core of the 5th generation or later, or an AMD Zen. [docs/tested.md](docs/tested.md) lists the CPUs it was
tested on, and what else a PC needs.

Ten real programs in a Linux virtual machine run at 58 % to 108 % of the speed of the same programs built for x86-64 and run on the host, 80 % in the
middle. Compilers and browsers reach about half ([all numbers](docs/speed.md#how-fast-whole-programs-are-for-m7)).

## Known limits

Signed pointers aren't checked, so a guest has less protection against its own bugs than on Apple's hardware. Programs for Intel Macs don't run in macOS. On a
busy PC the guest waits noticeably for its turn. [docs/limits.md](docs/limits.md) has the whole list.

## Try it

Each [release](https://github.com/steelbrain/rootstock/releases) has an archive for x86-64 Linux and one for arm64 Linux. This
runs a static arm64 Linux program:

```sh
tar xzf rootstock-*-x86_64.tar.gz
rootstock-*-x86_64/bin/run-user PROGRAM [ARGS...]
```

This starts Alpine Linux for arm64 in a virtual machine on your terminal, on an x86-64 host whose `/dev/kvm` you may use. Ctrl-] ends it:

```sh
curl -O https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/aarch64/netboot/vmlinuz-rpi
curl -O https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/aarch64/netboot/initramfs-rpi
rootstock-*-x86_64/bin/linux vmlinuz-rpi initramfs-rpi --append quiet
```

[crates/run-user](crates/run-user/README.md) and [crates/run-vm](crates/run-vm/README.md#linux-from-a-distribution) say more about the two. On an arm64 host a
system goes by QEMU: [crates/monitor-arm64](crates/monitor-arm64/README.md).

### macOS

[reims-vgpu](https://github.com/steelbrain/reims-vgpu) runs macOS on Rootstock. Its program `reims-ctl` downloads macOS from Apple, makes the virtual machine
and starts it, with the desktop drawn by the PC's graphics card. `reims-ctl doctor` says whether your PC can use Rootstock. Where it can't, QEMU emulates the CPU
by itself, which is much slower. Its nightly builds have Rootstock in them, and its
[install page](https://github.com/steelbrain/reims-vgpu/blob/master/docs/install.md) says what it needs.

To build QEMU with Rootstock and start it by hand: [docs/qemu.md](docs/qemu.md).

Rootstock has no connection with Apple and contains none of its code. You bring your own macOS, and Apple's license says where it may run.

## From source

You need a C compiler, whose linker is used, and [rustup](https://rustup.rs), which installs the toolchain that `rust-toolchain.toml` names.

```sh
cargo run --release -p run-user -- PROGRAM [ARGS...]
cargo run --release -p run-vm --example linux -- vmlinuz-rpi initramfs-rpi --append quiet
```

[AGENTS.md](AGENTS.md) has the rules for changing the code and how to check a change, for people and AI agents alike.

## More

- [docs/](docs/README.md): everything in depth
- [CHANGELOG.md](CHANGELOG.md): what each release brought

A bug report helps most with the CPU's name, the command, and the monitor's whole log. Please don't attach memory dumps or translation files of macOS: they
hold Apple's code.

## License

GPL-2.0-or-later OR LGPL-3.0-or-later, at your choice: see [LICENSE](LICENSE).

`spec/a64.tsv`, `crates/a64/src/names.rs` and the names of encodings in `crates/a64-tests/answers` are from
Arm's machine-readable architecture, which is BSD-3-Clause. Its notice, [spec/LICENSE-ARM](spec/LICENSE-ARM), goes with every copy, compiled
ones included.
