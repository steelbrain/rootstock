# monitor

The one program in the virtual machine that an ARM system runs in. It runs in ring 0, holds the translator and the x86
page tables, enters translated code, and answers what that code cannot do for itself. QEMU, or
[`run-vm`](../run-vm) in tests, starts it and provides the devices.

ARM programs (EL0) run in ring 3 and the ARM kernel (EL1) in ring 0, beside the monitor. The monitor keeps to one slot
of 512 GiB of addresses, at a place chosen anew at each start.

## Building and testing

```sh
cargo build --profile dist -p monitor --target x86_64-unknown-none
cargo xtask vm      # builds it with its self-tests and runs them in virtual machines
```

`cargo xtask vm` needs Linux on x86-64 with `/dev/kvm`, and `objdump`, with which it looks whether anything in the built monitor loses what an ARM
program has in the CPU's vector registers. What `cargo build` makes is an ELF file; `run_vm::flat` turns it
into the flat file a VMM loads. The tests that start Linux run only where `ROOTSTOCK_LINUX` names a directory with kernels, as
[`run-vm`](../run-vm/README.md#tests) says. Elsewhere they are left out, and the last line is `NOT RUN: Linux, as ROOTSTOCK_LINUX isn't set`.

The self-tests are in the monitor itself, behind the feature `selftest`: [`run-vm`'s tests](../run-vm/tests/machinery.rs)
start it with a test's number and read its log. Built for any other target the crate is an empty program, so that the
checks of the workspace run on every host.

Whether a vCPU can ever run code that an ARM CPU could not run there any more is asked by [`orders`](src/orders.rs): the
real runtime, code cache and spaces, with a small guest, one step at a time in an order that the test decides.
It is part of the crate's tests and runs on any host; its documentation says how long to run it for which change, and what
it can't show. A change to what [`order-tests.paths`](order-tests.paths) names gets 3,000 random orders of each history before it lands, any
other may do with 2,000 (`ORDERS=2000`).

Random orders find a fault once in thousands, if they do. So whatever guards such a place has an order that is planned for it (`hold_stops`), and
`cargo xtask slips monitor cache` takes these guards out one by one, in a copy of the tree, and fails if no planned order notices. It runs each
night. A new guard goes on its list, in [`slips.rs`](../../xtask/src/slips.rs).

`cargo xtask vm --checks bare_programs_see` asks the same of the monitor as it runs: before some of the entries into
translated code it compares the marks, the space and the return stack with ARM's tables, and units, gates, links and the lookup
table with what they are to be. It makes each new unit twice, and units that are there once more, so that what the translation
file has brought is compared too. The feature `checks` does the same with any other guest, and says in lines with `checks:`
what is wrong and how much it has compared. Every third large piece of memory is one [whose frames don't lie together](src/joined.rs) then,
and every one over 32 KiB, which is seldom needed otherwise: once the monitor has started, the heap loses all larger blocks. One in 64 of the
requests for which a `dsb` waits is sent [20 to 50 us late](src/checks/held_back.rs), so that one that doesn't wait is seen. A vCPU that
[comes back to the same fault for ever](src/tried.rs) ends the machine. What it can't see is said in [`checks.rs`](src/checks.rs).

It looks at every fourth entry to EL0 and every sixteenth to EL1, so what is wrong for a few milliseconds may pass unseen, and a
run without a line says less than it seems. In a machine with more than 16 vCPUs one whose check took over a millisecond, as they all wait for each other
on a host with few CPUs, goes without for as long. The lines say how many entries went unchecked, and how often
it forgot which `IC`s there were, for want of memory or as there were too many: a unit that should have gone by one of them is not found then. The last
line of `cargo xtask vm --checks` says in how many machines that was so. `cargo xtask vm --checks the_checks_tell` shows that they find what they are there
for: in its machines some `TLBI`s and `IC`s take effect 40 ms late, and every entry is looked at meanwhile. See [`plant.rs`](src/plant.rs).

To see where the time goes, `cargo xtask vm --counts --no-capture linux_runs` starts Linux on a monitor with the
feature `counts`. It names everything that translated code is left for, how often that was and how long it took. A
program can ask for the same between two of its own instructions: see [`counts.rs`](src/counts.rs). Lines with
`counts: late:` tell what halted vCPUs saw over a millisecond late, and for how much of that the host had no CPU: see
[`late.rs`](src/late.rs). Lines with `counts: locks:` tell for each pair of
places how long one waited for a lock while the other had it. Lines with `counts: deaf` tell what the monitor did in one piece for over 0.2 ms while no interrupt
could reach the vCPU, how often, and how long at most: see [`deaf.rs`](src/deaf.rs). Those with `counts: busy` tell the same without
the waits for other vCPUs, which last as long as the host leaves those without a CPU. Lines with `quiet:` tell what stood when no vCPU had had work for three seconds, and again
when that was over: see [`quiet.rs`](src/quiet.rs). Lines with `counts: regret` tell
what had to go for want of room and was needed again: see [`regret`](../regret/README.md). Lines with `counts: exits:` tell what the monitor leaves the machine for by itself, how
often and how long: see [`exits.rs`](src/exits.rs). Such a monitor also keeps what each vCPU did when, who woke whom and who waited for whom,
in memory that the host can read: see [`timeline.rs`](src/timeline.rs). `cargo xtask case --counts` writes it to files if ROOTSTOCK_TIMELINE names one. Lines with `samples:` tell which instructions the vCPUs were at, the
monitor's own and those of translated code by their ARM address, by the CPU's counters of cycles, instructions, stalls
and misses: see [`samples.rs`](src/samples.rs). The host has to give the machine such counters.
Lines with `regions:` tell how many samples of hot code were in second versions, how many of these were made, and why not more. With
`fates:` they tell the same by the last thing that came of the page a sample was in, with `walks:` where ways through the code
came to an end, with `way:` and `better:` each way and what was made of it: see [`better.rs`](src/better.rs) and [`hot.rs`](src/hot.rs). No monitor makes
second versions so far but the one of `cargo xtask vm --better`: it has the checks, and there all code is hot from its first sample on, so that
they are tested by whatever runs. As nothing else runs in them, that passes in full before a change lands that touches what
[`second-versions.paths`](second-versions.paths) names.
`cargo xtask budget LOG` makes of the log a table of the shares of
the time awake, and says what of it is counting. Two turns of the same differ by up to 2 points in the monitor's
share, and by up to 5 on 4 vCPUs, on a machine with other work: a smaller difference between two monitors takes
several turns of both, side by side.

With the feature `work`, units count the ARM instructions they do, in stretches from one branch to the next, and a line with
`work:` says where the host finds each vCPU's [`Work`](../state/src/vcpu.rs). Each stretch takes `Work::COSTS` x86-64
instructions to count, so the CPU's own count of ring 3's instructions without these, for each ARM one, compares the code of two
builds whatever else their starts did. It takes time: such a start is no measure of any other.

## Large pages of the host

Translated code and the page tables lie in the monitor's own memory, which QEMU takes from the host. The monitor maps it by 2 MiB, and that helps only where the host has given 2 MiB in one piece too. Then the CPU hardly ever
walks page tables for code. If not, macOS's programs take up to 2 % more cycles; nothing else changes.

The host gives them if `/sys/kernel/mm/transparent_hugepage/enabled` says `always` or `madvise`, and if it has free memory in pieces of that size. A host that has been
busy for days has few: `/proc/buddyinfo` counts the free pieces of each size, from 4 KiB on, doubling, so the tenth column is those of 2 MiB. More of them are there after a restart, or after `echo 1 > /proc/sys/vm/compact_memory` as root.

Whether a running VM got them:

```sh
awk '/^Size:/ { size = $2 } size == 4161536 && /^(Rss|AnonHugePages):/' /proc/PID/smaps    # PID: QEMU's
```

The mapping of that size is the monitor's memory. `Rss` is how much of it is used, and `AnonHugePages` how much of that is in large pages: about the same if all is well.

## Where things are

The [crate's documentation](src/main.rs) lists the modules. Start with `start.rs` (from the first instruction to every
vCPU on its own page tables), `way.rs` (into translated code and out of it), `host.rs` (what the runtime asks for),
`system.rs` (what an ARM kernel sees of its CPU, by [`el1`](../el1) and [`gic`](../gic)) and
`tables.rs` (the x86 page tables that ARM code runs on, filled by [`mmu`](../mmu)). `codes.rs` says which translated code
a vCPU may run, and `spaces.rs` which program is which. `store.rs` is the translation file, if the VMM keeps one.

Every build says how long a vCPU let no interrupt in, as macOS may stand still for that time: a line for each time of 50 ms or more, such as
`monitor: vCPU 2 heard nothing for 312 ms at a device (0x10013040), until 163204 ms after the start; the host had no CPU for it for 2 ms, and its thread left the CPU 1 times`, and at the machine's end
the longest of each kind, how many were over 20 ms, and which vCPU the longest one of those was on and until when (`src/hearing.rs`). A thread that left the CPU though the host had one for it waited for something in the host: at a device for the VMM's answer, and elsewhere for memory of the machine's that was read from the disk, say. One that never left it did work of the monitor's all the time. `in a nap for another` is a wait for a lock or an answer whose vCPU has no CPU, `in its sleep` one for work. A vCPU without work that comes back 50 ms or more behind its timer, though
the host had a CPU for it, says so too: `rested for 4970 ms past its timer`, with what woke it at last and what its timer was set to.
Once a minute it says for how much of it the vCPUs had something to do, all together and the busiest one, and the host had no CPU for them, and how the heap stands (`src/minute.rs`).

When the monitor finds its own state wrong it writes why to the log, tells the VMM, and stops the machine. A panic also names who called, as
`+0x...` from the monitor's first byte, the last one first. What an earlier call left on the stack may be among them. They are addresses of the file as it was linked, and each is
behind a call:

```sh
llvm-symbolizer -i -C -f -e target/x86_64-unknown-none/release/monitor 0x...
```
