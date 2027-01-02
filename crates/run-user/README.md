# run-user

Runs ARM code in an ordinary process: translated on x86-64, on Linux or macOS, and in place on arm64 Linux
([how](../../docs/arm64-host/README.md)). The translator and the replaced instructions are tested here, without the monitor.

- `Tester` runs single instructions and short sequences on given registers and memory. It is the `Machine` that
  [`a64-tests`](../a64-tests) compares with a real chip.
- `run-user` runs a whole static arm64 Linux program, with [`linux-user`](../linux-user) for its system calls:

```sh
cargo run --release -p run-user -- [--store FILE] [--misled SEED] PROGRAM [ARGS...]
```

Build a program for arm64 Linux and run it. It prints `hello from aarch64`:

```sh
echo 'fn main() { println!("hello from {}", std::env::consts::ARCH) }' > hello.rs
rustc --target aarch64-unknown-linux-musl -C linker=rust-lld hello.rs
cargo run --release -p run-user -- ./hello
```

With a store, what is translated is kept in that file, and the next run takes it from there. It holds the program's code
in another form, so treat it as you would the program. Units are only taken from it by the build of `run-user`, and on
the kind of CPU, that they were made by and for.

It ends with the program's status, with 128 and the signal's number if a signal ended the program, or with 125 if
`run-user` itself failed. The program sees one thread and a read-only file system.

It uses [`xlate`](../xlate). Where that does not know an instruction yet, the program ends with signal 4, and the message
says which word it was. `Tester` takes any translator: xlate's own tests give it xlate, and the ones here a small
one, in `src/small.rs`, whose units they know byte by byte.

Real programs, busybox, Lua, SQLite's own tests, a C compiler and Python among them, are built in a container on an ARM
host with Docker, where each also shows what is right. They are built twice, for any ARM CPU and, in DIR/signed, for ARMv8.4 with
signed returns, and both have to say the same: the host's CPU needs what Apple's have for that. Any x86-64 host then compares, without a store, with one, and
with units made by false words (`--misled`). On an arm64 host, where nothing is translated, each runs once:

```sh
cargo xtask programs make DIR
cargo xtask programs record DIR
cargo xtask programs run DIR [NAME...]
```

`run` takes less than a minute and fails if one program ends or writes anything other than there: run it before a change to
the translator lands. `record` is for a change to a script of `scripts/programs/src`: it copies those into DIR and notes again
what each program does, with Docker on an ARM host too. Copy DIR to other hosts as a whole: beside `expected` lies a sum over
`src`, and where the two don't match `run` says so and compares nothing. SQLite's larger fuzz files, `fuzzcheck-1` and so on, run only if they are named.

`cargo xtask programs speed DIR` compares the time of ten loads with that of the same programs made for x86-64, and
their output too. `--hot NAME` says where the time of one goes, and `--cost [NAME...]` which kinds of ARM instructions cost
most, as `cargo xtask speed --cost` does for its programs. `--branches NAME` says which of the branches in the translated code
are taken, which nothing had foretold and which were guessed wrong, by what they are there: links, lookups, returns,
branches inside of a unit. That needs a large core of an Intel CPU of the 12th to 14th generation.

What a unit costs from the file, and what to translate it:

```sh
cargo timed -p run-user --bench store
```

## A program whose pointers are all signed

[`examples/signed.c`](examples/signed.c) is a small program as arm64e has them: its calls, returns, pointers to functions and
tables of them are signed. It needs no library. clang and lld build it on any CPU, by their version 21 in Ubuntu 26.04 or 23 in Alpine 3.25;
Debian 13's version 19 is too old:

```sh
clang --target=aarch64-linux-pauthtest -mcpu=apple-m1 -fptrauth-calls -fptrauth-returns -fptrauth-intrinsics \
  -O2 -ffreestanding -fno-stack-protector -nostdlib -static-pie -fPIE -fuse-ld=lld -Wl,-z,norelro \
  -Wl,--defsym=signed_data='ADDR(.rela.dyn)' -Wl,--defsym=signed_data_end='ADDR(.rela.dyn)+SIZEOF(.rela.dyn)' \
  crates/run-user/examples/signed.c -o signed
cargo run --release -p run-user -- ./signed
```

It writes the same on an x86-64 PC and on a Raspberry Pi 4, whose CPU ends it with "Illegal instruction" if it runs without `run-user`:

```
fib(25) by signed returns: 75025
a million calls by signed pointers: 10418216247439280
bits of a pointer that its signature changed: 0
```

With signatures the last line would not be 0: here signing leaves a pointer as it is ([why](../../docs/differences.md#6-known-differences-from-an-arm-cpu)).

## Where things are

- `src/code.rs`: memory for units, and their stubs.
- `src/thread.rs` and `src/thread/`: into translated code and out of it, by stubs and by signals.
- `src/tester.rs`: one instruction case. `src/program.rs`, `src/main.rs`: one program.
- `src/store.rs`: the translation file as an ordinary file.
- `src/misled.rs`: a translator that is told false words, tables, pointers and hints wherever a unit doesn't list them.
- `src/features.rs`: what the host's CPU has beyond the least. `run-user` translates for all of it.

It takes over SIGSEGV, SIGBUS, SIGTRAP, SIGFPE and SIGURG of its process, and passes on what does not come from
translated code.

## On an arm64 host

Programs that need a newer CPU than the host's, for one built for Apple's first chip with signed pointers, run on any
that has at least ARMv8.0 and CRC32. There is no store, as nothing is translated. Any host builds it:

```sh
cargo build --release -p run-user --target aarch64-unknown-linux-musl
```

- `src/arm64/patches.rs`: the replaced words, as [`inplace`](../inplace) says, and their stubs.
- `src/arm64/by_other_means.rs`: the words that are done in Rust, most of them by `xlate`.
- `src/arm64/program.rs`, `src/arm64/cpu.rs`: one program, and the way into its code and out of it, by signals and,
  for its system calls, by stubs. The first call at each place is caught by a seccomp filter, so a process runs one
  program and no other after it.
- `src/arm64/tester.rs`, `src/arm64/vm.rs`: one instruction case, in a small virtual machine, as some kernels don't give
  a process the addresses that the cases have.

The tests that compare with a real chip need `/dev/kvm` and are left out unless asked for:

```sh
cargo test --release -p run-user --test chip -- --ignored --nocapture
```
