# suspend

The state of an ARM machine as bytes, for a machine that is suspended in one [`monitor`](../monitor) and goes on in another. Only
what ARM's architecture knows is in them: registers, interrupts, timers, which vCPUs are on. What the monitor keeps besides, such as page
tables and translated code, it makes again. Memory and devices are the VMM's to save. Why it is so:
[docs/suspend.md](../../docs/suspend.md), section 2.5.

```rust
image.vcpu(number, Parked::At(vcpu, pc));                   // each vCPU, as it stops
image.machine(&promises, counter, &engine, &gic, vcpus);    // the last one to stop

let saved = Saved::check(&words, &promises)?;               // in the new monitor
saved.vcpu(vcpu, &machine)?;                                // of each vCPU, then
saved.gic(&gic, &mut room)?;
```

It is pure logic without unsafe code. A register goes in as the ARM system would write it, by `el1::write`, and has to read as it was. So a state is
taken as it is or refused by name, and nobody has to say what each register may hold.

**A change of what is written, or of the order, is a new `FORM`.** The form before it has to be read as well, and all others are refused. A register that `el1` gets anew has to go
into `src/registers.rs`: the test `what_goes_out_comes_in_whole` writes all registers that there are, and fails until it is there.

- `src/lib.rs`: the form, out and in. `src/registers.rs`: a vCPU's registers that are only words. `src/promises.rs`: what the guest was told
  about its machine, which has to be true in the new one.
- `cargo nextest run -p suspend` for this crate, and `cargo xtask vm suspended` for whole machines.
