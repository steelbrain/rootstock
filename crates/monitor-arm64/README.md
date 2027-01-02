# monitor-arm64

The one program in the virtual machine that an arm64e system runs in on a plain arm64 host, whose CPU lacks some of what
Apple's CPUs have ([how](../../docs/arm64-host/README.md)). [`monitor`](../monitor) does the same on x86-64 hosts.

It runs at EL1, and the system's kernel and programs both at EL0: on the CPU as they are, but from copies of their code in
which some words are replaced. QEMU starts it with KVM on its plain `virt` machine, with a GICv2, in place of a kernel, and
provides the devices. The least CPU has ARMv8.0 and CRC32.

## Building and testing

```sh
cargo build --profile dist -p monitor-arm64 --target aarch64-unknown-none-softfloat
cargo xtask arm64 HOST bare_programs linux   # its tests, on an arm64 Linux machine that `ssh HOST` reaches
```

The file it makes is flat and goes into memory as it is. [`src/lib.rs`](src/lib.rs) says what else lies there, and
[`tests/guests.rs`](tests/guests.rs) starts it so. The machine needs QEMU and `/dev/kvm`, and for the tests with Linux
the kernels (`Image-*`) and `initramfs.cpio` in `~/rootstock-arm64/linux`, or where `ROOTSTOCK_LINUX` says.

The bare programs are told what the chip has that answered, FEAT_LSE2 among it, and Linux is not: `Boot` in `src/lib.rs`.

Built for any other target the crate is an empty program, so that the checks of the workspace run on every host.

## Where things are

The [program's documentation](src/main.rs) lists the modules. Start with `start.rs` (from the first instruction to Rust),
`way.rs` (into guest code and out of it), `vcpu.rs` (what it stopped for), `tables.rs` (the page tables it runs on) and
`copies.rs` (its code).

When the monitor finds its own state wrong it writes why to the serial port and stops the machine.
