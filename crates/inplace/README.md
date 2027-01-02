# inplace

For an arm64 host: which instructions its CPU can't do as they are, and what takes their place.

On such a host guest code runs on the CPU itself, from copies of its pages in which only some words are replaced
([docs/arm64-host](../../docs/arm64-host/README.md)). `vet` says what becomes of a word:

```rust
use inplace::{Fate, Guest, Tags, Thread, vet};

let tagged = Tags { low: true, high: false };
let guest = Guest {
    thread: Thread::Memory, code_tags: Tags::default(), data_tags: tagged, same_fpcr: true, sees_clrex: false,
    has_other_view: true, kernel: None,
};
let retaa = vet(0xd65f_0bff, &guest);
assert!(matches!(retaa, Fate::Word(0xd65f_03c0)));      // RET
```

| Fate | Meaning |
|---|---|
| `Same` | The CPU does it as the guest's would. These are named one by one, so a word nobody thought of never runs |
| `Word` | One other word does it |
| `Stub` | A branch to a few words elsewhere does it |
| `Trap` | It is done by other means, or is undefined for the guest too |

A `Stub` borrows registers and gives them back. Where the CPU stops in the middle of one, `Stub::leave` says how to come
to the state before the instruction or behind it, so the guest never sees one in between.

A copy can't be read. `load_through` gives a load that has hit one a stub that reads the page itself at another address.

The host's CPU has ARMv8.0 with CRC32, and nothing more is asked of it. Signing and checking a pointer leave it as it is.

`operate` does the instructions on registers that trap, in Rust; most of them are `xlate`'s.

The crate is pure logic without memory or unsafe code, so it is tested on any host.

## Where things are

- `src/fate.rs`: what becomes of each word. `src/bodies.rs`: the stubs, one kind of instruction each.
- `src/kernel.rs`: the registers and accesses that only a kernel's code has.
- `src/through.rs`: loads from pages whose copies run.
- `src/loops.rs`: small loops that are done whole in one stub.
- `src/calls.rs`: a system call without its exception, for a host in the same process.
- `src/stub.rs`: borrowed registers, and the way out of a stub. `src/asm.rs`: the encodings that stubs use.
- `src/done.rs`: what traps and is done in Rust.
- `src/tests.rs`: among others, that nothing newer than the CPU is left as it is, over Arm's table of encodings.
