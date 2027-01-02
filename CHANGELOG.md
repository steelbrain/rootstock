# Changelog

What someone who uses Rootstock notices. Each release has a section here, the newest first. While Rootstock is in beta, any release may change any
interface, and says so under "Changed".

The number in "monitor ABI" is `MONITOR_VERSION` of [monitor_abi.h](crates/abi/include/monitor_abi.h). A monitor and the program that starts it, such as
QEMU, must have the same one.

## Unreleased

### Changed

- Several programs that compile at the same time are done sooner: four loops of gcc in a Linux with four virtual processors by some 4 %.
- On x86-64 hosts, going from one of the guest's programs to another takes some 7 to 10 % fewer cycles, and coming back to the same one some 20 %.
- A system call, an interrupt and a fault each take some 65 cycles less on x86-64 hosts, as before 0.1.0-beta.11, whose mend had made a small system call some 17 % slower.

### Fixed

- On a CPU with AVX-512 and also AVX-VNNI-INT8 or the instructions for SHA-512, a guest would have ended at its first `SDOT`, `UDOT`, `USDOT` or `SUDOT`, or `SHA512H`. We have no such CPU:
  this was found, and the mend tried, by translating every instruction for each set of features that a CPU can report.
- On a guest kernel with 48 bits of address, some starts of a program built with Go 1.26 or later seemed to hang: Go's compiler took 717 seconds in one of 600 starts, and 0.4 in the others. Go chooses the place of
  its memory by chance, and 2 of 256 such places are where x86 has the kernel's, so each access was done by hand. A program now gets page tables of its own for that, and these starts take as long as the others. What the
  kernel copies to or from such memory is still slow, [as docs/limits.md says](docs/limits.md#linux-kernels-with-48-bits-of-address-on-x86-64). Since 0.1.0-beta.6.

## 0.1.0-beta.11 - 2027-01-02

Monitor ABI 8, as in 0.1.0-beta.10. **On x86-64 hosts, update if programs run in your guest that you don't trust**: every earlier version has the flaw below. A machine that was suspended under beta.3 or a later one can go
on with this one, as the forms in which it was saved are still read. But reims-vgpu's `reims-ctl` resumes it with the monitor that saved it, so there the flaw is gone only once the guest has been shut down and started again.
The monitor's log names its version at each start. The first start after the update translates everything anew. Tried with macOS 27.3.1 on two AMD CPUs: a new machine on one, and on the other one that was suspended under beta.10 and goes on. On Windows, on one Intel CPU, the monitor's 18 self-tests and our 49 ARM test programs passed, and macOS 27.3 came to its desktop in two starts with reims-vgpu's graphics device. It also ran once without one.

### Security

- **A program in the guest could take over the guest's kernel, and the monitor beside it.** On x86-64 hosts, a program written for that could change the registers of what ran on another virtual processor, and go on from there.
  Now a program reaches the registers of its own virtual processor alone, and the monitor no longer relies on what such a program could change. What a program does to its own harms itself alone. The flaw gave no way
  to the host: the hypervisor, KVM or that of Windows, and the CPU keep that apart from everything in the virtual machine. arm64 hosts don't have the flaw. We found it ourselves, and know of nobody who has used it.

### Changed

- While the machine rested, Rootstock looked which ways the branches of programs go, and translated the same code once more by that, for the next start. It no longer does, which saves 40 to
  70 seconds of processor time in a new machine's first hour. What was translated so took a fifth more room, and no program that we timed was steadily faster by it.

### Known limits

- On a guest kernel with 48 bits of address, as most distributions' have, about one start in 128 of a program built with Go 1.26 or later is hundreds of times slower and may seem to hang. It has been so since these kernels start, in 0.1.0-beta.6, and
  [docs/limits.md](docs/limits.md) says why. macOS isn't affected.
- macOS can stand still for moments, as single virtual processors wait for the translation file. The longest that we saw: 1.8 s, soon after a machine went on that had been suspended
  under 0.1.0-beta.5, on a busy host whose disk is reached over the network.
- In a virtual machine that is itself a guest, as at cloud providers, the system may stall for moments and could, rarely, run wrong: on one such host, interrupts that go to several virtual processors at once seemed to arrive late or not at all.
- Pairs of LDXR and STXR that take the first node off a list still stop the other virtual processors, for some microseconds each.
- With a watchpoint set, a program is slow while it uses memory near the watched address.
- On arm64 hosts a debugger in a guest can't step through a program, and has no watchpoints.

[docs/limits.md](docs/limits.md) has the whole list.

## 0.1.0-beta.10 - 2027-01-02

**On x86-64 hosts, use 0.1.0-beta.11 instead if programs run in your guest that you don't trust.** With this version such a program could take over the guest's kernel.

Monitor ABI 8, as in 0.1.0-beta.9. **On arm64 hosts use this version and not 0.1.0-beta.9**, whose guests end there if they have more than one virtual CPU. A machine that was suspended under beta.3 or a later one can go
on with this one, as the forms in which it was saved are still read. But reims-vgpu's `reims-ctl` resumes it with the monitor that saved it. There what is new below begins once macOS has been shut down and started again.
The first start after the update translates everything anew. Tried with macOS 27.3 on an AMD and an Intel CPU, each also with a machine that was suspended under beta.9 and one from beta.8, and on an arm64 host with programs and Linux on several virtual CPUs.

### Fixed

- On arm64 hosts a guest with more than one virtual processor ended at its start, in 0.1.0-beta.9 alone.
- A machine that was suspended under 0.1.0-beta.6 is no longer refused with "vCPU 0 can't have ... in FPCR". A system that had written bits there which its CPU doesn't have
  kept them in that version alone, and every version since refused it. It goes on now.

### Changed

- With QEMU, the log's line of each minute also comes from a guest whose virtual processors all go on without any interrupt, as in a loop that has them off.

### Known limits

- On a guest kernel with 48 bits of address, as most distributions' have, about one start in 128 of a program built with Go 1.26 or later is hundreds of times slower and may seem to hang. It has been so since these kernels start, in 0.1.0-beta.6, and
  [docs/limits.md](docs/limits.md) says why. macOS isn't affected.
- macOS can stand still for moments, as single virtual processors wait for the translation file. The longest that we saw: 1.8 s, soon after a machine went on that had been suspended
  under 0.1.0-beta.5, on a busy host whose disk is reached over the network.
- In a virtual machine that is itself a guest, as at cloud providers, the system may stall for moments and could, rarely, run wrong: on one such host, interrupts that go to several virtual processors at once seemed to arrive late or not at all.
- Pairs of LDXR and STXR that take the first node off a list still stop the other virtual processors, for some microseconds each.
- With a watchpoint set, a program is slow while it uses memory near the watched address.
- On arm64 hosts a debugger in a guest can't step through a program, and has no watchpoints.

[docs/limits.md](docs/limits.md) has the whole list.

## 0.1.0-beta.9 - 2027-01-02

**On x86-64 hosts, use 0.1.0-beta.11 instead if programs run in your guest that you don't trust.** With this version such a program could take over the guest's kernel.

**On arm64 hosts, don't use this version**: a guest with more than one virtual CPU ends at its start. Use 0.1.0-beta.10 instead. x86-64 is not affected.

Monitor ABI 8, as in 0.1.0-beta.8. A machine that was suspended under beta.3 or a later one can go on with this one, as the forms in which it was saved are still read. But
reims-vgpu's `reims-ctl` resumes it with the monitor that saved it. There what is new below begins once macOS has been shut down and started again. The first start after the
update translates everything anew. Tried on an AMD and an Intel CPU, with macOS 27.3: a machine that was suspended under beta.8 goes on. On the AMD CPU, so does one from beta.3.

### Fixed

- On x86-64, a Linux whose kernel has 48 bits of address could read or write the monitor's memory inside the virtual machine, which mostly ended the machine: if its kernel took a fault or an interrupt, came back to the
  middle of its own code with other numbers in its registers, and one of those was a wild address in the one part of 512 GiB in which the monitor is. No kernel does that without a mistake of its own. The host
  was not in reach. Since 0.1.0-beta.6.
- A debugger in a guest can use six breakpoints in the CPU's registers and four watchpoints at a time, as on a Mac. It was told of two of each. Tried with all ten at once in Linux and in macOS 27.3. There the lldb of Xcode 26.6 starts programs in C, Objective-C and Swift or takes hold of running ones, stops at breakpoints, steps and watches variables, which 0.1.0-beta.8 was only tried for in Linux. A machine that was
  suspended under an older version goes on with two until it is started anew. One that was started under this version and is suspended can't go on with 0.1.0-beta.8 or older:
  that is refused before anything has run.
- The log's line of each minute could claim that the machine had stood still for a thousand seconds or more, when it had not. It happened when the host kept a virtual processor
  waiting at the wrong moment.

### Faster

- `run-vm` runs a Linux whose kernel has 48 bits of address, as most distributions' standard kernels have, some 11 % faster where many short programs run: 64 compilers, one after the other, take 170 ms of CPU for 192
  on a Zen 4. The monitor's memory didn't begin at a large page of the host's then, so the machine had it in pages of 4 KiB. A suspended machine that goes on gains in the same way if its
  memory lay so. QEMU begins it there already, so nothing changes for macOS.

### Changed

- Every minute the log says for how much of it the busiest virtual processor had something to do, beside all of them together. One that is always busy among eight
  made 13 %, which looked like a machine with nothing to do.
- That line also comes from a guest whose virtual processors are all busy without a pause. There was none until now if one had a single virtual processor that looped, say.

### Known limits

- On a guest kernel with 48 bits of address, as most distributions' have, about one start in 128 of a program built with Go 1.26 or later is hundreds of times slower and may seem to hang. It has been so since these kernels start, in 0.1.0-beta.6, and
  [docs/limits.md](docs/limits.md) says why. macOS isn't affected.
- macOS can stand still for moments, as single virtual processors wait for the translation file. The longest that we saw: 1.8 s, soon after a machine went on that had been suspended
  under 0.1.0-beta.5, on a busy host whose disk is reached over the network.
- In a virtual machine that is itself a guest, as at cloud providers, the system may stall for moments and could, rarely, run wrong: on one such host, interrupts that go to several virtual processors at once seemed to arrive late or not at all.
- Pairs of LDXR and STXR that take the first node off a list still stop the other virtual processors, for some microseconds each.
- With a watchpoint set, a program is slow while it uses memory near the watched address.
- On arm64 hosts a debugger in a guest can't step through a program, and has no watchpoints.

[docs/limits.md](docs/limits.md) has the whole list.

## 0.1.0-beta.8 - 2027-01-01

**On x86-64 hosts, use 0.1.0-beta.11 instead if programs run in your guest that you don't trust.** With this version such a program could take over the guest's kernel.

Monitor ABI 8, as in 0.1.0-beta.7. A machine that was suspended under beta.3 or a later one can go on with this one, as the form in which it is saved is still read. But
reims-vgpu's `reims-ctl` resumes it with the monitor that saved it. There what is new below begins once macOS has been shut down and started again. The first start after the
update translates everything anew. Tried on an AMD and an Intel CPU, with macOS 27.3: a machine that was suspended under beta.7 goes on.

**Don't use the nightly and the weekly build of 30 December 2026** (`nightly-2026-12-30.40973d9` and `2026-12-30.40973d9`): with them a guest can stand still for good. In a test of ours a Linux guest that
built programs did. The change that caused it is in neither 0.1.0-beta.7 nor this version.

### Fixed

- On arm64 hosts a program that maps new code near other code of its own, where the monitor had put replacing code before, could go on at a wrong address when it first ran the
  new code. That happened if another virtual processor looked for room at that place in the same moment, and gave wrong results or a fault. Found and mended by
  [SirBryan](https://github.com/SirBryan) in [#4](https://github.com/steelbrain/rootstock/pull/4).
- A debugger in a guest can go on from a breakpoint and step through a program, on x86-64 hosts. Until now the CPU did not stop behind the one instruction that a debugger asks for, so the program ran on to its end or crashed: in gdb
  after the first breakpoint, in lldb after the first or second.
- Watchpoints work, and so do breakpoints that the CPU's registers hold (`watch` and `hbreak` in gdb, `watchpoint set` in lldb), on x86-64 hosts. Until now a program never stopped at one. Tried in
  Linux, not yet in macOS.
- In `run-vm` a virtual processor that reads the translation file no longer waits while another thread of the process maps or unmaps memory, on Linux 6.5 and later. It asked the kernel with
  `mincore` what of the file is in memory, which stands in line for that. In QEMU, whose accelerator asked in the same way on file systems such as bcachefs, all of them stood for up to
  0.38 s at a time after a suspended macOS went on. The accelerator has the same change in its source, but
  reims-vgpu's nightly build of 1 January 2027 doesn't have it yet.
- Since 0.1.0-beta.7 a program could take the wrong side of a condition such as `a < b && !(c < d)`. It had to have set its thread to take the smallest numbers, denormal ones, for zero, as
  code for sound often does and programs that GCC links with `-ffast-math`; the same place had to have met NaNs or such numbers about a hundred times; and then it compared a NaN with such a number there. We
  know of no program that met this.

### New

- On Windows, reims-vgpu's nightly builds use Rootstock on CPUs of AMD's too, from that of 1 January 2027 on. The monitor could do without the timer that Windows lacks there since
  0.1.0-beta.6; QEMU tells it now what it needs for that. Made by
  [tungdo8842](https://github.com/tungdo8842), who had macOS 27.3.1 on a Ryzen 5 7600 with it, in [qemu-reims-vgpu#38](https://github.com/steelbrain/qemu-reims-vgpu/pull/38).

### Faster

- Programs that write code as they run, as LuaJIT and the engines of Java and JavaScript do, take less time in Linux guests whose kernel has pages of 4 KiB, as most have. Each time such a program wrote code, all translated code that lay in the same
  64 bytes or reached into them was thrown away, also where nothing had changed. LuaJIT makes its traces in 39 % less time, on a Ryzen 7 8745H. Kernels with pages of 16 KiB, macOS's among them, weren't affected.
- Loops that LuaJIT compiles run faster where they calculate with floating-point numbers, most of all on Zen 4. In such a loop many checks lead out, and translated code took each for a way that is gone half of the time, so it
  kept the loop's numbers in memory. On a Ryzen 7 8745H in a Linux guest the benchmark spectral-norm takes 218 ms where it took 426 (LuaJIT on the CPU itself: 158), and scimark's sparse matrix 1,633 ms where it took 1,742. On a Core i9-13900H spectral-norm gains less, 8 %.
- Where the monitor's memory is full, as on a PC with 8 GB, the translated code of pages in use no longer goes for places of 64 bytes that belong to it and lie in the way of other code. In a start of macOS with
  4 GiB and 8 virtual processors 151 MiB of code that had gone came again in 20 minutes, where it was 944 MiB, one start each.
- What is kept beside translated code takes a little less memory, as more of its entries are in a short form. Where the monitor's memory is full, that leaves room for more code.

### Changed

- In the log's line of each minute on waits for the monitor's own locks, the place in the source is the one that waited longest. It was the one that had the lock.

### Known limits

- macOS can stand still for moments, as single virtual processors wait for the translation file. The longest that we saw: 1.8 s, soon after a machine went on that had been suspended
  under 0.1.0-beta.5, on a busy host whose disk is reached over the network.
- In a virtual machine that is itself a guest, as at cloud providers, the system may stall for moments and could, rarely, run wrong: on one such host, interrupts that go to several virtual processors at once seemed to arrive late or not at all.
- Pairs of LDXR and STXR that take the first node off a list still stop the other virtual processors, for some microseconds each.
- Watchpoints, and breakpoints that the CPU's registers hold, were tried in Linux guests, not in macOS. A program is slow while it uses memory near a watched address.
- On arm64 hosts a debugger in a guest can't step through a program, and has no watchpoints.

[docs/limits.md](docs/limits.md) has the whole list.

## 0.1.0-beta.7 - 2026-12-30

**On x86-64 hosts, use 0.1.0-beta.11 instead if programs run in your guest that you don't trust.** With this version such a program could take over the guest's kernel.

Monitor ABI 8, as in 0.1.0-beta.6. A machine that was suspended under beta.3 or a later one can go on with this one. But reims-vgpu's `reims-ctl` resumes it with the
monitor that saved it. There what is new below begins once macOS has been shut down and started again. The first start after the update translates everything anew. Tried on an AMD and an Intel CPU,
with macOS 27.3: a machine that was suspended under beta.6 goes on.

### Fixed

- A program that writes code as it runs could find other values in ten of its vector registers (V0 to V7, V16 and V17), if it had something in them between telling
  the CPU of new code (`ic ivau`) and waiting for that (`dsb`), and the kernel went to another program just then. It takes a PC whose CPU has the SHA instructions: every
  Ryzen, and Intel's from about 2021 on. All betas before this one had that. We found it by reading. Engines such as Java's call a function for these two steps, and any
  function may change these registers, so we know of no program that it did harm to.
- A lock-free list, or another pair of exclusive instructions with something in between, waits no longer for a slow device. While one virtual processor read or wrote a device's
  register, such a pair of any other failed again and again until the device had answered: over 6 million times in 3 s in our test. All betas before this one had that.
- On a host that is a virtual machine itself, a program could stand for good at a lock or a list that it takes something from with a pair of exclusives. It has to be alone for
  that for a moment, and gave the other virtual processors 50 us to stop, at each try. Where they always take longer, the next try now waits for twice as long. Most likely that is why one of our tests stood
  for five minutes on one of GitHub's machines (EPYC 9V45).
- Under Windows macOS could stand still for minutes while other programs used all of the PC's CPUs: its virtual processors slept in a row for one lock of the
  kernel's, and each was given a CPU only some 3 ms after it was woken. While wakes are that late, one that waits for a lock stays awake for a while first.
  In both of two starts beside 12 busy programs macOS then came to its desktop, after 89 and 93 s, on a PC with 12 threads.
- On arm64 hosts a program or a kernel could be told that its code is missing, at an address where it never was. That could happen when two virtual processors
  found at once that the room for the code that replaces single instructions was full. We found it by reading, and have seen it only with a pause made on purpose.
- On arm64 hosts, as that room was full, a page of code made in that very moment could lead into replacing code that was gone. No run has shown a wrong result
  from it. Found by [SirBryan](https://github.com/SirBryan) in [#2](https://github.com/steelbrain/rootstock/issues/2).
- On arm64 hosts a program or a kernel could also be told that its code is missing if the host took a virtual processor's CPU away for a moment just as the
  system mapped something near that code. This too was seen only with a pause made on purpose. Found and mended by [SirBryan](https://github.com/SirBryan) in
  [#2](https://github.com/steelbrain/rootstock/issues/2).

### New

- The boot block says what `MIDR_EL1` reads: `midr`, behind the fields that were there. 0 is the monitor's own number, as before. For macOS machines it is to be that of Apple's own virtual machines, `0x610f0000`. A machine that was suspended keeps the number that it knows until it starts again.
- The monitor writes into the boot block, as it starts, where its memory for translated code begins and how long it is, for a program that wants to put that memory into large pages.

### Faster

- How much of its memory the monitor gives to translated code, and how much to what it keeps about that, goes by the last four starts with the same translation file in
  which either ran full, on a machine of the same size. In three cases of ours that need more room than there is, a fifth less code had to go in the fifth such start.
  A first start, with no such file, gives translated code 6 % more than before where the monitor has 3.4 GiB, as that is what ran full in all 14 starts of macOS that we looked at.
- Code that calculates what has no answer again and again, such as zero times infinity or zero by zero, no longer stops the virtual processor for each, which took
  0.6 to 0.8 us. After 100 at one place the translated code does it by itself. Ray tracers do so where they look whether a ray that runs along an axis meets a box.
- Code learns that at any number of places. Before, none of them learned if more than sixteen came up by turns, as with comparisons and sums of products that meet a NaN. macOS draws a dragged window with products of matrices that have a NaN, some 200
  times a picture, which was 0.15 ms of the 8.3 that a picture at 120 Hz may take. The monitor's line a minute says how often an instruction raised such an exception.
- The monitor's file says where the translated code of the guest's kernel will be, so that a program that starts it can have that code, which runs more than any other, in the host's large
  pages before the guest takes them all: `MONITOR_KERNELS_CODE` in the monitor's header. In 48 MiB of large pages macOS's kernel takes 9 % fewer cycles for the same work, which is 2 % of all
  that macOS's translated code takes, measured on a Zen 4 with windows dragged beside a browser. A program that doesn't look at it goes on as before.
- On CPUs without AVX-512 code that uses more vector registers than there is room for keeps in the CPU what it writes often, before what it only reads. The product of matrices with four rows
  by eight columns takes 29 % less time on a Core i9-13900H, with six rows 6 %, and a loop that sums something up while it uses 15 other registers 16 %.
- Code that uses ARM's rarer instructions for flags (`RMIF`, `SETF8`, `SETF16`, `AXFLAG` and `XAFLAG`) no longer leaves for the slow way of the monitor at each. They
  took some 175 ns each and now take 0.5 to 4.3 ns, measured on an EPYC 7763.
- Programs that turn numbers into integers no longer stop the virtual processor at some common ones: at the least integer itself, which a program that keeps numbers within 32 bits
  has for all that are below; from 2^63 on and between 0 and -1 for integers without a sign; at 2^31 - 1 where FPCR says how to round; and at large ones for `FRINTA`.
- Programs that write code as they run, as Java and browsers do, wait less: the first of the two `DSB`s around each `IC IVAU` no longer stops the virtual processor.
- Pictures with three or four bytes a pixel, as libjpeg-turbo and OpenCV read and write them, and other data by threes: an LD3 or ST3 is 1.4 to 4 times as fast on a Ryzen 7 8745H, and
  with 32 or 64 bits an element 1.4 to 3.6 times as fast on a Core i9-13900H. A program of ours that
  changes the order of a picture's colours and lays it over another takes 19 % less on the Ryzen.
- A program that comes to code which is translated already, but for another address, as libraries of a browser's processes are, takes it over in half the time: 7 us for a page in place of 15, in a
  bench of ours on an EPYC 7763. And where more than 32 programs have the same page, it finds a copy that an ended one has left, where all of the page could be translated anew for each.

### Known limits

- A program can take the wrong side of a condition such as `a < b && !(c < d)`. It has to have set its thread to take the smallest numbers, denormal ones, for zero, as code for sound often does and programs that GCC links with
  `-ffast-math`; the same place has to have met NaNs or such numbers about a hundred times; and then it compares a NaN with such a number there. We know of no program that met this. Mended in 0.1.0-beta.8.
- macOS can stand still for moments, as single virtual processors wait for the translation file. The longest that we saw: 1.8 s, soon after a machine went on that had been suspended
  under 0.1.0-beta.5, on a busy host whose disk is reached over the network.
- In a virtual machine that is itself a guest, as at cloud providers, the system may stall for moments and could, rarely, run wrong: on one such host, interrupts that go to several virtual processors at once seemed to arrive late or not at all.
- Pairs of LDXR and STXR that take the first node off a list still stop the other virtual processors, for some microseconds each.

[docs/limits.md](docs/limits.md) has the whole list.

## 0.1.0-beta.6 - 2026-12-30

**On x86-64 hosts, use 0.1.0-beta.11 instead if programs run in your guest that you don't trust.** With this version such a program could take over the guest's kernel.

Monitor ABI 8, as in 0.1.0-beta.5.1. A machine that was suspended under beta.3 or a later one can go on with this one. But reims-vgpu's `reims-ctl` resumes it with the
monitor that saved it. There what is new below begins once macOS has been shut down and started again. The first start after the update translates everything anew. Tried on an AMD and an Intel CPU,
with macOS 27.3: a machine that was suspended under beta.5.1 goes on.

### Fixed

- Guests with more than 32 GiB of memory start on x86-64. In all betas before this one they ended at once with "the heap has no room for page tables". They may have up to 192 GiB, as before, and whoever gives more, or too little to the monitor for that many vCPUs, reads so in a sentence.
- In all betas before this one, up to 900 KB of what was translated last before a machine shut down could be missing from the translation file, once the
  monitor's memory was in small pieces. The next start translated it again. Now it is written, and the monitor's log says so if anything on its way to the
  file is not in it.
- In very rare cases a program ran outdated code for a moment, or code of another program, and could crash. That was so in all versions before. It took several virtual processors and
  a page of code that was taken away or thrown out in the very moment in which another of them came to it. Three such ways are closed. 0.1.0-beta.5.1 closed the first of them, and its section
  names the other two. Our tests found one of those two, as they had found the first, and the other was found by reading; we know of no guest that met any.
- Once the room for translated code was full, as it is after some minutes with many programs or an iOS simulator, a virtual processor that made room for more finished that
  before it took an interrupt. Now an interrupt can stop it between two pieces of that work, and it goes on afterwards. Where eight wanted room at once, one of them heard nothing
  for up to 2.6 ms in our test, on a Zen 4 with nothing else to do, most of it while it waited for the others.
- Under Windows the monitor starts on AMD's CPUs too, where it ended with "the CPU has no the TSC deadline timer". The program that starts it passes on how fast the other timer counts, `apic_hz`, and `MONITOR_COUNTS` in the
  monitor's header says that it can go by that. What has run there so far is in [windows.md](docs/windows.md#amds-cpus). The accelerator for QEMU isn't public yet.
- SB, which a kernel puts where the CPU must not run ahead, by a guess, into what a program may not see, did nothing, though the guest was told that it is there. Now it
  holds the CPU back. Linux has it in the programs that others give it to run in the kernel (BPF).
- A loop that takes roots of negative numbers no longer stops the virtual processor for each of them. Compilers make such loops of `sqrt(d > 0 ? d : 0)`, as in a ray tracer.
- If the monitor had no memory left just as it was to write code to the translation file, that code was left out of it. Now it goes there once there is some, or a
  little at a time as the machine shuts down.
- On a host that keeps nothing of the translation file in memory, `bin/linux` could ask for a part of it again and again and never have it whole. It then translated that code anew.
- On arm64 hosts a program or a kernel could be told that nothing answers at an address that was fine, if another virtual processor gave the page back in the
  very moment of the access. It took an access that the monitor does by hand, such as
  an atomic that is not aligned. Found and mended by [SirBryan](https://github.com/SirBryan) in
  [#1](https://github.com/steelbrain/rootstock/pull/1).
- On arm64 hosts a virtual processor could stop at one access for good, if the system had cleared the access flag of the code that ran, as macOS does.
  Also found and mended by [SirBryan](https://github.com/SirBryan) in [#1](https://github.com/steelbrain/rootstock/pull/1).
- `bin/linux` runs the monitor as QEMU does on hosts whose CPU can send interrupts from one virtual processor to another by itself (`Y` or `1` in `/sys/module/kvm_amd/parameters/avic` or
  `/sys/module/kvm_intel/parameters/enable_ipiv`): it has KVM switch that off for its machine. Our tests don't cover the monitor with it on. If KVM refuses, it says so and goes on.
- A program in `run-user` that asks which groups it is in is told that it is in none but its own. In all betas before this one Busybox's shell said of a file that belongs to somebody else that it can't be read.

### New

- The header `monitor_abi.h` lists what the monitor asks of a CPU, `MONITOR_NEEDS`, for a program that says beforehand whether a PC can run it.
- Linux kernels with 48 bits of address start on x86-64, by `run-vm`. Most distributions build their standard arm64 kernel so, and until now you needed another one. In QEMU they
  need one whose accelerator knows the monitor's call MONITOR_CALL_WIDER, and has a new monitor go on with the machine then. Without that they are refused, as before. With a random place for the kernel (KASLR), which `run-vm` gives now too,
  Debian 13 takes as long as without.
  Seldom, where Linux has put itself in a place that the monitor's first layout doesn't have, the start takes about 0.9 s longer for each GiB of the guest's memory.
- The boot block says how the guest numbers its vCPUs: `cpu_numbers`, until now `reserved`. 0 is as before, by 16, so that vCPU 16 is 0x100. 1 is all in a row, so that vCPU 16 is 0x10, as in macOS's
  own description of a virtual Mac. With up to 16 vCPUs the two are the same. A monitor that knows the field says so with `MONITOR_NUMBERS_CPUS` in its header, and one from before numbers by 16 without a word. So a program
  that starts macOS with more than 16 vCPUs has to look for that first. macOS 27.3 comes up with 18, 20 and 24 numbered in a row.
  With more than 16 numbered the other way its kernel stops as it starts ("No redistributor for CPU 16"), and the monitor's log now has a line about that.
  So QEMU has to number the CPUs of its Mac board in a row, and tell the monitor so. Up to 16 need nothing new.
- A line in the log when the guest starts a CPU that the machine doesn't have, with the number that it asked for, and one when the guest resets the machine, with how long after its start.
- A machine with more vCPUs than the monitor's memory is enough for is refused as it starts, with a sentence that says so. Before, the monitor ended with "memory allocation failed" as one of them was started.
  The 1 GiB that QEMU gives at the least is enough for 64.

### Faster

- The kernel's translated code no longer has more room set aside than it takes: 96 MiB at most, where it was an eighth of all. A monitor with 3.5 GiB has 100 MiB more for
  programs that way, so more of them fit before the first translated code has to go.
- What the monitor keeps about translated code takes less room, and now the code itself gets what that left empty. A monitor with 4 GiB has some 200 MiB more for
  programs' code, an eighth, before the first of it has to go.
- The first start after an update no longer has the host read up to 4 GiB of the translation file ahead that the version before had written and the new
  one can't use.
- Loops of a few instructions, such as those that clear or copy memory, went at half speed where their code happened to lie in two of the CPU's cache lines.
  They no longer do.
- Pictures and video that a program decodes by itself, as there is no video hardware in the machine, take less time: the arithmetic that saturates,
  which such code is made of, no longer waits for itself. An inverse transform of 16 by 8 numbers takes 70 % less on a Ryzen 7 7840HS, and 42 to 49 % less on a Core i9-13900H.
- SHA-512 takes about half the time on CPUs with instructions for it, which are Intel's Arrow Lake, Lunar Lake and Panther Lake. That was measured on an Arrow Lake laptop.
- On Intel's 12th to 14th generation, table lookups over two to four registers take 16 to 43 % less time, shifts that round 20 to 50 %, and loads of three
  registers at once 29 to 50 % on the small cores. Dot products of bytes take half the time, by an instruction that these CPUs have and that nothing had looked for. Measured one by one on a Core i9-13900H.
- Encryption with AES takes 25 % less time for each block on a Ryzen 7 8745H and 44 to 48 % less on a Core i9-13900H, and SHA-1 takes 13 to 36 % less. Looking for a free place in
  one of Rust's hash tables, as Firefox does, takes 31 to 52 % less. These are loops of our own, each measured alone; no whole program was.
- Undoing the filters that a PNG's rows are stored with, as each program that opens one does, takes 6 % less time on a Ryzen 7 8745H, and 11 to 16 % less on the large cores of a
  Core i9-13900H (5 % on its small ones). That is a loop of our own, not a whole program.
- Cryptography with large numbers, as RSA and elliptic curves have them. In Debian on an AMD EPYC 9V74, OpenSSL signs
  with RSA of 2,048 bits 650 times a second, where it did 496 times, and with P-256 32,800 times, where it did 25,600.
- Rounding a number that no integer of 32 or 64 bits is near enough to, such as a time in milliseconds, took 0.6 us each time, and takes 1 ns. JavaScriptCore does
  that for a number that may be an integer. In Bun a turn of a loop with `Math.floor` of such numbers takes 43 ns in place of 1,071, and one with
  `s = s * 16807 % 2147483647` 34 in place of 653.
- Four numbers at once to integers without a sign, rounded to the nearest, or with bits behind the point: 1 ns or less, in place of 0.2 us.
- Code that meets a NaN again and again in a comparison, a maximum or minimum, or a sum of products no longer stops the virtual processor for each.
- Estimates of a reciprocal or of a root (FRECPE and FRSQRTE of single numbers) are quick for zeros and infinities too, as code meets them that makes
  vectors one long. Before, one such number among four took some 0.2 us.
  After 100 at one place each takes 0.5 to 4.5 ns (AMD EPYC 9V74). In JavaScript a comparison with `undefined` is one with a NaN.
- Programs that shift vectors by a register, with rounding and without an overflow (SQSHL, UQSHL, SQRSHL and UQRSHL of 16 and 32 bits), as neural networks with small integers and
  some code for pictures do: a loop that scales sums to bytes took 4,061 ms on an Intel Core i9-13900H and takes 76; built for that CPU it takes 24
  (`cargo xtask speed quantize`, best of seven).
- A program that asks for memory ahead of its use gets it, where that was left out before. `zstd` compresses at level 9 with 37 MB/s in place of 24 on a Core i9 of
  the 13th generation, by its own bench.
- Code that finds 1 / sqrt(x) from ARM's estimate and steps of Newton's, as graphics and physics do to make a vector one long, takes 12 % less
  time in a loop of our own on a Ryzen 7 7840HS.
- Loops went on slower for as long as they ran once one of their numbers had raised an exception of the CPU, as the root of a number below zero does, or once
  a pointer with a tag had been met. They no longer do. A loop that looks for the ball that a ray meets takes 12 % less time on a Core i9-13900H.
- Neural networks in numbers of 8 bits, on CPUs that multiply unsigned bytes by signed ones alone, which are all but Intel's newest: a loop of our own as
  libraries for ARM's SDOT have it takes 37 % less time on a Core i9-13900H, and 24 to 38 % less on a Ryzen 7 8745H with other work.
- The same with ARM's instructions for matrices of bytes, SMMLA and USMMLA, which libraries take where the CPU has them: two loops of our own with SMMLA
  take 39 % less time on a Ryzen 7 8745H.
- Pictures and neural networks that are calculated in numbers of 16 bits take 17 to 19 % less time, in loops of our own on a Core i9-13900H. They still take several
  times as long as in numbers of 32 bits, as x86 has no arithmetic on these. That is for macOS: Linux programs mostly
  take their code for 32 bits now, see below.
- On CPUs without AVX-512, code with hundreds of instructions between two branches that works on many vectors, as that for pictures often does, waits less for memory.
  Decoding a JPEG and drawing a picture by our own programs take 11 % less time each on a Core i9-13900H.

### Changed

- Linux guests on x86-64 are no longer told that the CPU calculates with numbers of 16 bits (`fphp`, `asimdhp` and `asimdfhm` in `/proc/cpuinfo`), as x86 has no such arithmetic but on a few
  CPUs. Programs that ask then take the code that they have for 32 bits, and are faster by it: Geekbench 6 has 923 points for one core's floating point on a Zen 4, where it had 854 and 857,
  and its parts Background Blur and Photo Filter take less than half the cycles. The instructions still work. A machine that was suspended under an older beta goes on and is told what it was. For macOS nothing changes.

### Known limits

- macOS can stand still for moments, as single virtual processors wait for the translation file. The longest that we saw: 1.8 s, soon after a machine went on that had been suspended
  under 0.1.0-beta.5, on a busy host whose disk is reached over the network.
- On Windows, while other programs use every core of the PC, macOS can stand still. It goes on once they leave a core free. We have seen this only while macOS starts. Giving the machine fewer virtual processors helps, about a third of the PC's threads.
- In a virtual machine that is itself a guest, as at cloud providers, the system may stall for moments and could, rarely, run wrong: on one such host, interrupts that go to several virtual processors at once seemed to arrive late or not at all.
- Pairs of LDXR and STXR that take the first node off a list still stop the other virtual processors, for some microseconds each.

[docs/limits.md](docs/limits.md) has the whole list.

## 0.1.0-beta.5.1 - 2026-12-29

**On x86-64 hosts, use 0.1.0-beta.11 instead if programs run in your guest that you don't trust.** With this version such a program could take over the guest's kernel.

This is 0.1.0-beta.5 with one fault mended, and nothing else in it is changed. Monitor ABI 8, as there, and the state of a suspended machine has the same form.

### Fixed

- A virtual processor could run code of a page that its own program doesn't have, and that program could then crash or compute something wrong. It took two programs that have a page of code
  in common, on two virtual processors, and the monitor throwing out translated code of that page at the moment in which one of them came to it. It is in every beta so far, since
  0.1.0-beta.1. One of our tests with random orders of events found it. We haven't seen it in a guest, but can't tell how often it happened in one.
  This closes one way in which it could happen, not all: see below.

A test of its own holds it: `a_unit_that_goes_as_a_vcpu_looks_at_its_tables_is_not_what_it_finds`.

### Known limits

- There is a second and rarer way to the same fault, over what a virtual processor remembers of the calls that it is in. We found it by reading the source.
  Our tests can show it step by step; we haven't seen it in a guest. It is closed in the next version.
- There is a third way, in all versions so far: a page of code is taken from one program while another still has it at the same address, and a virtual processor of the first has looked
  for that page right before. It can then run the page's old code for a moment. A test that tries random orders of such steps found it on 29 December; we know of no guest that met it.
  The next version closes it too.
- And all those of [0.1.0-beta.5](CHANGELOG.md#010-beta5---2026-12-29).

## 0.1.0-beta.5 - 2026-12-29

**On x86-64 hosts, use 0.1.0-beta.11 instead if programs run in your guest that you don't trust.** With this version such a program could take over the guest's kernel.

Monitor ABI 8, as in 0.1.0-beta.4. The state of a suspended machine has the same form as in beta.4, so one that was suspended under
beta.3 or beta.4 can go on with this one. But reims-vgpu's `reims-ctl` resumes it with the monitor that saved it. There what is new below begins once macOS has been shut down and started again. The first
start after the update translates everything anew. Tried on an AMD and an Intel CPU, with macOS 27.3: a machine that was suspended under beta.3 goes on,
and so does one that was suspended under this version.

### Fixed

- A program that loads something between LDXR and STXR no longer stops the other virtual processors, unless the address of that load comes from what LDXR has read. In an iOS
  simulator the runtime does this whenever it gives an object another class, and that still slowed the whole guest down in 0.1.0-beta.4. While a simulator with iOS 26.5 started in macOS 27.3.1, with
  8 virtual processors, 5,234 such pairs a minute kept the others out, for 0.08 s of that minute in all. With beta.4 it was 0.3 to 2 million, for 2.3 to 12.5 s.
  A new iPhone 17 with iOS 26.5 took 1:47, 3:21 and 1:52 to start for the first time, by `simctl bootstatus`. We don't know yet what the slow one waited for. With beta.4 it took 4:20 and with beta.3 9:46,
  one try each. That was in macOS 27.3.1 on a Ryzen 7 8745H with 8 virtual processors.

### Known limits

- On x86-64 a guest with more than 32 GiB of memory doesn't start, in this beta and in all before it: the log says "the heap has no room for page tables".
- macOS can stand still for moments, as single virtual processors wait for the translation file or do work that the monitor has put off. The longest that we saw in this version: 1.4 s, while
  an iOS simulator started for the first time. In beta.4: 0.7 s, soon after a suspended machine went on.
- Pairs that take the first node off a list still stop the others, for some microseconds each: there STXR has to fail if the list has changed meanwhile.
- A program can go wrong if it reads a number at a fixed place between the two, writes something that hangs on it, and relies on STXR to fail if that number has changed. By ARM's rules it may rely on that. We know of
  no such program. Where a compiler makes such a pair of C or Swift, the same source built for a newer CPU goes wrong on every CPU. [plan.md](docs/plan.md#6-known-differences-from-an-arm-cpu) says it in full.

[docs/limits.md](docs/limits.md) has the whole list.

## 0.1.0-beta.4 - 2026-12-29

**On x86-64 hosts, use 0.1.0-beta.11 instead if programs run in your guest that you don't trust.** With this version such a program could take over the guest's kernel.

Monitor ABI 8, as in 0.1.0-beta.3. A machine that was suspended under that one can go on with this one: tried once each on an AMD and an Intel CPU, with macOS 27.3. But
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

[docs/limits.md](docs/limits.md) has the whole list.

## 0.1.0-beta.3 - 2026-12-29

**On x86-64 hosts, use 0.1.0-beta.11 instead if programs run in your guest that you don't trust.** With this version such a program could take over the guest's kernel.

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

[docs/limits.md](docs/limits.md) has the whole list.

## 0.1.0-beta.2 - 2026-12-29

**On x86-64 hosts, use 0.1.0-beta.11 instead if programs run in your guest that you don't trust.** With this version such a program could take over the guest's kernel.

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

**On x86-64 hosts, use 0.1.0-beta.11 instead if programs run in your guest that you don't trust.** With this version such a program could take over the guest's kernel.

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

[docs/limits.md](docs/limits.md) has the whole list.
