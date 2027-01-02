# Suspending a machine

## 2.5 Suspend and resume

A machine can be stopped, its state written, and later go on in a new monitor, also one of another version. `run-vm` does it for bare programs and Linux in `cargo xtask vm suspended`; our QEMU does it for macOS.

**The rule: only what ARM's architecture knows goes out, in a form of its own, never the monitor's memory.** So a state outlives the monitor that wrote it. What the monitor keeps besides is a cache of that and of the guest's memory, and a new
monitor makes it again.

| Goes out, some 30 KB (crate `suspend`) | Is made again | The VMM's |
|---|---|---|
| Each vCPU's registers, both levels, with timers, debug registers and the keys of signatures | x86 page tables, watches, address spaces | RAM, the firmware's memory, every device |
| Which vCPUs are on, orders to start, a kick that a vCPU hasn't had | Units, links, return stacks: from the translation file, by digest | The interrupt lines' words, saved as they are |
| The interrupt controller whole | What a `DSB` still had to finish: a new monitor has nothing older than the guest's memory | The translation file, which may have changed meanwhile |
| The virtual counter as one count, read after the last vCPU has stopped. It goes on when the new monitor is ready, just before the first vCPU | The exclusive monitor, open, and the event register, set: ARM allows both at any time | The time of day |
| The AES engine's work, without its keys | | |

**What the guest was promised has to hold in the new machine**, or the resume is refused by name: the number of vCPUs and interrupts, the memory map, the width of physical addresses, the counter's frequency, the size of a cache line, and each identity
register as it read it. The new monitor shows those again, whatever its own are, and refuses only what it can't do. What a signed pointer looks like belongs to it too: the guest's memory is full of plain ones.
The VMM can ask for that while it loads the state, before it marks it as used or changes anything on a disk: `Boot.looks_only`. So a state that is refused stays as good as it was, for the monitor that wrote it.

**How the vCPUs come to a whole moment.** Each parks between two ARM instructions, also those that sleep or are switched off; nobody waits for a parked one. A vCPU that sleeps in `WFI` or `HVC` is shown behind it, as ARM and PSCI allow a wait
to end at any time. The last one that parks writes what is shared. Parks are numbered, so that a slow vCPU isn't counted twice.

**A state is used once.** From the first ARM instruction on, the disk goes on without it, and a second machine from the same state would destroy the first one's file systems. So the VMM marks it as used before that instruction, for good, and refuses it if a file
of the machine has another length or time than when it was saved. A disk that was put back with its old length and old time isn't noticed. Who has nothing left that takes the state starts the machine as after a power cut.

**The counter stands still** while a state is away. So the guest's time of day is behind by the pause until something sets it: for macOS one of reims-vgpu's kexts does, from the machine's clock. A counter that jumps instead was tried: macOS 26 bore up to 12 hours,
but an open WebGL page in Safari lost its picture at 2 minutes, and programs with time limits of their own ended early.

**A state holds all of the guest's memory, and so its passwords and keys.** It has to stay on the user's disk with the rights of the disk image.

What has run, macOS 27.3 with 8 vCPUs, up to 29 December 2026: more than twenty returns on a Zen 4 and a Core, after 0 seconds to 10 minutes. Each time the picture, unsaved text, files, network and clock were right. In one of them, on a busy machine, macOS was slow for half a minute afterwards; why isn't shown, the host's disk is likely. On a quiet Core with 8 GiB and an NVMe disk the save took 3.6 to 4.8 s for 3 to 4.6 GB packed, and the picture was back 4.4 to 5.1 s after the start; a start from
shut down has its desktop there at 21 s. On slower disks and busy machines a save took 9 to 42 s and the picture was back 4 to
15 s after the start, in one case 33 s. In that one a thread that reads the translation file ahead was busy for 20 s. It has been mended since, and takes less than a tenth of a CPU: six returns with the mend, on another machine with the same kind of disk, took 5 to 11 s. It isn't possible with an NVIDIA card, nor while a video is decoded or encoded in the guest. Connections to the outside
are gone afterwards.

## 2.6 When the host sleeps

**Open: no host was put to sleep to see.** By the documents the guest's counter jumps by the whole sleep if the host suspends to idle, and does something that KVM's documentation doesn't say if it suspends to RAM. macOS bears a jump, but Safari's
pictures don't (2.5). So the VMM has to make the sleep not exist for the counter, and it can without the monitor:

1. It holds one of systemd-logind's [delay locks](https://systemd.io/INHIBITOR_LOCKS/) for `sleep`, and is told before the host sleeps.
2. It takes every vCPU out of `KVM_RUN`, notes the host's counter and each vCPU's offset, and lets go of the lock.
3. Afterwards it moves every offset (`KVM_VCPU_TSC_OFFSET`) by the same difference, so that the vCPUs still agree, and writes each deadline again.

`run-vm` does steps 2 and 3 in a test that needs no sleep (`src/sleep.rs`): the offsets are moved as if three minutes had gone by, or as if the counter had begun anew, and two vCPUs that read it all the time see neither a jump nor a step
back. Our QEMU has all three steps, off by default. What is left is one sleep of a real laptop.
