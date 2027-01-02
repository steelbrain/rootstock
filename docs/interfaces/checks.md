# 10. How a change is checked

| Part | Check |
|---|---|
| `a64` | Every encoding of a published ARM table decodes, and nothing the table lacks; registers and extensions are the table's; `against-llvm`: outside SVE, SME and AMX, each word prints as LLVM prints it |
| `xlate` | `a64-tests`: each case's registers, flags, FPSR and memory equal the ones a real ARM chip gave; again with each memory access made to fault and then done by hand, which takes the state from before the instruction. Blocks of many instructions too, also interrupted after every host instruction and with each access made to fault once, which must find the state between two instructions |
| Order of memory | `whole`: what the CPU has to do of itself ([rule 9](rules.md)). `litmus`: several vCPUs store and load at once, in every way that ARM orders, and no round may end as ARM forbids. In a process, on Intel and AMD; in a VM through the bare program `order`, at both levels, inline and by hand |
| `cache` | Random insert, link, drop from several threads; no lookup ever returns a unit whose frame or mapping was dropped, one that a drop overtook between copy and `place` among them |
| `mmu` | Random page tables: `walk` equals a plain model of the ARM manual; `Shadow` on a simulated machine with store buffers and a TLB that fills by itself, at random and interrupted at every step |
| Which code a vCPU runs | `monitor`'s [order model](../../crates/monitor/src/orders.rs): the real cache, runtime and spaces with a small guest, in every order of the vCPUs' steps that there is time for; no vCPU runs what an ARM CPU could not find there any more. A change to what `Codes`, or any other part of these, is asked for changes the model's guest in the same commit: otherwise the model goes on asking as before, passes, and shows nothing of the change |
| Monitor | Bare ARM test programs in `run-vm`; the same ones run on real ARM hardware |
| All | Traces against QEMU's translator, block by block |
