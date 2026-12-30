# Changelog

What someone who uses Rootstock notices. Each release has a section here, the newest first. While Rootstock is in beta, any release may change any
interface, and says so under "Changed".

The number in "monitor ABI" is `MONITOR_VERSION` of [monitor_abi.h](crates/abi/include/monitor_abi.h). A monitor and the program that starts it, such as
QEMU, must have the same one.

## Unreleased

## 0.1.0-beta.5.1 - 2026-12-29

This is 0.1.0-beta.5 with one fault mended, and nothing else in it is changed. Monitor ABI 8, as there, and the state of a suspended machine has the same form.

### Fixed

- A virtual processor could run code of a page that its own program doesn't have, and that program could then crash or compute something wrong. It took two programs that have a page of code
  in common, on two virtual processors, and the monitor throwing out translated code of that page at the moment in which one of them came to it. It is in every beta so far, since
  0.1.0-beta.1. One of our tests with random orders of events found it. We haven't seen it in a guest, but can't tell how often it happened in one.
  This closes one way in which it could happen, not all: see below.

A test of its own holds it: `a_unit_that_goes_as_a_vcpu_looks_at_its_tables_is_not_what_it_finds`.

### Known limits

- There is a second and rarer way to the same fault, over what a virtual processor remembers of the calls that it is in. We know it from reading the source; no test has shown it yet.
- And all those of [0.1.0-beta.5](CHANGELOG.md#010-beta5---2026-12-29).

## 0.1.0-beta.5 - 2026-12-29

Monitor ABI 8, as in 0.1.0-beta.4. The state of a suspended machine has the same form as in beta.4, so one that was suspended under
beta.3 or beta.4 can go on with this one. But reims-vgpu's `reims-ctl` resumes it with the monitor that saved it. There what is new below begins once macOS has been shut down and started again. The first
start after the update translates everything anew.

### Fixed

- A program that loads something between LDXR and STXR no longer stops the other virtual processors, unless the address of that load comes from what LDXR has read. In an iOS
  simulator the runtime does this whenever it gives an object another class, and that still slowed the whole guest down in 0.1.0-beta.4. While a simulator with iOS 26.5 started in macOS 27.3.1, with
  8 virtual processors, 5,234 such pairs a minute kept the others out, for 0.08 s of that minute in all. With beta.4 it was 0.3 to 2 million, for 2.3 to 12.5 s.

### Known limits

- Shortly after a suspended machine goes on, macOS can stand still for moments: single virtual processors wait for the translation file. Seen once, in beta.4, 20 to 30 seconds after
  it went on, on a host whose disk was busy: 0.7 s at the longest.
- Pairs that take the first node off a list still stop the others, for some microseconds each: there STXR has to fail if the list has changed meanwhile.
- A program can go wrong if it reads a number at a fixed place between the two, writes something that hangs on it, and relies on STXR to fail if that number has changed. By ARM's rules it may rely on that. We know of
  no such program. Where a compiler makes such a pair of C or Swift, the same source built for a newer CPU goes wrong on every CPU. [plan.md](docs/plan.md#6-known-differences-from-an-arm-cpu) says it in full.

[README.md](README.md#known-limits) has the whole list.

## 0.1.0-beta.4 - 2026-12-29

Monitor ABI 8, as in 0.1.0-beta.3. A machine that was suspended under that one can go on with this one: tried once, with macOS 27.3 on an Intel CPU. But
reims-vgpu's `reims-ctl` resumes it with the monitor that saved it. There what is new below begins once macOS has been shut down and started again. The first
start after the update translates everything anew.

### Fixed

- Programs that count who uses an object with a pair of instructions, LDXR and STXR, and look at a flag in between, stopped all other virtual processors for each such count, in all betas before
  this one. Now such a count stops nobody. Programs that are built for CPUs without the newer atomic instructions count so; macOS's own count in another way. The table
  below is from a small program of ours that does nothing but count.
- The kernel of macOS uses a register of Apple's when it runs an Intel program. The monitor didn't have it, so the first such program stopped the whole guest. Now it
  keeps what is written there. Intel programs in macOS remain unsupported: we haven't started one yet.
- One thread of a guest could hold up all of its other vCPUs for up to 16 ms, again and again: with a load-exclusive, another load, and a store-exclusive that it never tries a second time,
  or in the middle of which it loses its vCPU. Now that takes 0.1 ms at a time, and a twentieth of any 10 ms at most.

Time for one count, the middle of five starts, with the least and the most (`cargo xtask case retain`, 8 virtual processors, Intel Core i9-13900H, 29 December 2026):

| Programs that count at once | 0.1.0-beta.2 | 0.1.0-beta.4 |
|---|---|---|
| 1 | 4,200 ns (3,551 to 4,516) | 10.1 ns (9.3 to 11.5) |
| 4 | 16,458 ns (14,269 to 16,976) | 10.3 ns (9.8 to 10.7) |
| 7 | 25,436 ns (25,029 to 26,742) | 10.3 ns (10.1 to 10.5) |

Two tests hold it: `whoever_counts_holders_of_objects_stops_no_other_vcpu` fails if such counts stop others, and the program `exclusives` fails if a count or a list
comes out wrong.

### New

- Every minute the log says what waits for the monitor's own locks came to: how long vCPUs with something to do waited in all, the longest wait and the
  place in the source that had the lock, and the longest time in which no vCPU ran the guest's code though one waited to, each with the time of day. The time
  of day is there on Linux hosts whose clock is the CPU's counter, as nearly all are. It also says how full the monitor's store of translated code is, how much went to make
  room there, and the longest that a vCPU was at getting new code and at making room for it. If a vCPU had to be alone in the machine for a pair of exclusives,
  it says how often, and for how long the others were kept out.

### Faster

- A vCPU that is busy some seconds after a start no longer loses a whole picture's time at once. The monitor asked all known code in one go which
  ways its branches take, which cost up to 16.5 ms. Now it asks in small parts, and that is lost in the noise of our test.

### Changed

- The state of a suspended machine has a new form. This version still goes on from one that beta.3 saved, but an older version can't go on from one that this
  version saved, and says so. Don't try it: as reims-vgpu's QEMU is on 29 December 2026, the disk counts as changed after such a try, so this version refuses
  the state as well, and macOS has to be started anew without what was open in it. `reims-ctl` takes the right version by itself.
- The translation file gives the disk back what older versions left in it, a minute after a start, but for the last version before this one. A copy of
  a real file went from 3.2 GiB to 1.5 with the first update, and to 0.2 with the next. A machine that was suspended under a version older than that goes on,
  and translates again what it needs.

### Known limits

- The iOS simulator is still slow in this version. We have found more code that stops the other virtual processors, and are working on it.
- The flag that a program looks at when it counts so can be out of date, if other processors changed the count and changed it back in that moment. It can hurt code that is right only because the
  store-exclusive also vouches for what it looked at in between. We know of no such program. [docs/plan.md](docs/plan.md) has it among the
  differences from an ARM CPU. The same program built with newer instructions has that on every CPU.

[README.md](README.md#known-limits) has the whole list.

## 0.1.0-beta.3 - 2026-12-29

Monitor ABI 8, as in 0.1.0-beta.2. A machine that was suspended under that one can go on with this one: tried once each on an AMD and an Intel CPU, with
macOS 27.3. But reims-vgpu's `reims-ctl` resumes it with the monitor that saved it. There what is new below begins once macOS has been shut down and started
again.

### New

- A program that starts the monitor can first ask whether a suspended machine can go on, before anything of it has changed: `looks_only` in
  [monitor_abi.h](crates/abi/include/monitor_abi.h). The ABI stays 8, and a flag in the monitor's file says that it knows this.

### Faster

- With many programs open in macOS the monitor keeps 8 % more translated code in the same memory, so less of it has to be read again from the
  translation file.
- `run-user` on Zen 4 CPUs: a small interpreter whose loop is one `switch` takes a third fewer cycles in our test. Lua and Python take as many as before.

### Changed

- From the next version on, an update that doesn't change how code is translated keeps what was translated before. Until now, one that changed only a test
  of the translator, or a part of it that is switched off, had everything translated anew. This version still does that once.

### Fixed

- Code that keeps running while the guest's kernel changes mappings was slower in both betas than it had been before them. Most of that is mended, not all:
  in our test on a Zen 4 one round of such code takes 157 ns, where the betas took 270 and what was before them 127. It is this case alone that is quicker.
- A program could see half of what another virtual processor had written with one LDP or STP of two 32-bit registers, where ARM promises both halves at
  once. It took an access that the monitor does by itself, as it seldom does. A test found it; no guest is known to have met it.
- When `bin/linux` refuses a kernel, it gives the address of the page that says which start. It named a file that only the source has.
- A guest that goes on from a suspended state no longer sees the time that the monitor needs to start: its clock went on meanwhile, for half a
  second with a translation file of macOS's.

### Known limits

- With a program such as Chrome open, dragging and scrolling in macOS can stutter. When a large program is started for the first time, all of macOS can
  stand still for a moment. Neither is mended yet.
- On a CPU with fast and slow cores, give macOS no more virtual processors than there are fast cores. On an Intel CPU with 6 fast ones, nine drags of a
  window had 66 late pictures with 8 virtual processors, and 9 with 6. `reims-ctl` chooses so for a new macOS where there are 6 fast cores or more.

[README.md](README.md#known-limits) has the whole list.

## 0.1.0-beta.2 - 2026-12-29

Monitor ABI 8, as in 0.1.0-beta.1. A machine that was suspended under that one can go on with this one: tried once, with macOS
27.3 on an AMD CPU. But reims-vgpu's `reims-ctl` resumes it with the monitor that saved it. There the mends below begin once macOS has been shut down and
started again.

### New

- `bin/linux` in the archive for x86-64 starts an arm64 Linux in a virtual machine, with its console on your terminal.
  [crates/run-vm](crates/run-vm/README.md#linux-from-a-distribution) says which kernels start.

### Fixed

- A guest's program could, very seldom, run code of a page that its page tables no longer led to. It took two pages at one address, of which one had left and
  come back. A test with a fault planted in it showed it. No guest is known
  to have met it.
- A kernel with 48 bits of address is refused with a sentence that says so, where the log had a crash before.
- `run-user` gives a program the name of its thread. Static busybox programs of some distributions began with "unsupported: system call 167".

### Changed

- macOS can be run with what is public: [reims-vgpu](https://github.com/steelbrain/reims-vgpu)'s `reims-ctl` starts it on Rootstock, and its QEMU has the accelerator
  that both releases need. [docs/qemu.md](docs/qemu.md) says how to build and use it by hand.
- The monitor's log begins with its version and the CPU's features, so that a log from somebody else's PC can be read.

## 0.1.0-beta.1 - 2026-12-29

The first release. Monitor ABI 8.

### What it runs

- Static arm64 Linux programs, as commands, on x86-64 Linux: `run-user`.
- arm64 Linux in a KVM virtual machine on x86-64, with a kernel that uses at most 47 bits of address.
- On plain arm64 Linux hosts: programs built for arm64e, in a process, and an arm64e Linux in a KVM virtual machine. Tested on a Raspberry Pi 4.
- arm64e macOS 26 and 27 to the desktop, in a KVM virtual machine on x86-64. This needs a QEMU with an accelerator for Rootstock, which this release doesn't
  contain.

Tested on AMD Zen 4, 13th-generation Intel Core and ARM Cortex-A72.

### Known limits

- Pointer signatures are not checked.
- Kernels that use 48 bits of address are refused on x86-64. Many distributions' standard arm64 kernels are such.
- The guest waits noticeably when other programs keep the PC busy.
- No breakpoints for debuggers in a guest, and no Intel programs in macOS.
- Virtual machines need a Linux host.

[README.md](README.md#known-limits) has the whole list.
