# xlate

The translator: ARM instructions go in, a [`Unit`](../unit) of x86-64 code comes out.

It takes the instructions that the entry reaches inside one page, in one pass, and gives each its x86 code. A unit is entered
and left with the registers in fixed places (the `Plan` of [`state`](../state)); inside, a loop or the whole unit may keep
others in the host's registers. ARM's flags stay in x86's from the instruction that sets them to
the one that reads them, and are saved only where something in between would overwrite them.

Three rules shape everything here; section 9 of [docs/interfaces.md](../../docs/interfaces.md) has the rest:

- At every host instruction that can fault, all ARM registers have their values from before the ARM instruction.
- An instruction that is not covered becomes a call that reports it. It is never guessed and never skipped.
- A unit depends on nothing beyond the bytes it was made from and its `Ctx`.

## Where things are

- `src/region.rs`: which instructions become one unit, which of them stand behind the rest as they were never seen to run, and which
  flags are still read.
- `src/switch.rs`: where a branch through a compiler's table goes, so that the cases of a `switch` are in the unit.
- `src/maps.rs`: which ARM registers the unit, each of its loops and what lies between two calls have in host registers, and when they come
  and go.
- `src/lone.rs`: which vector registers have nothing above a lone number where a loop begins.
- `src/emit.rs`: what every emitter works with: registers, flags, the side table, the ways out.
- `src/integer.rs`, `src/branch.rs`, `src/memory.rs`, `src/atomics.rs`, `src/system.rs`, `src/fp.rs`, `src/vector.rs`: one
  kind of instruction each.
- `src/vector/rounds.rs`: finds all rounds of SHA-512 on a block where they stand in a row; `src/vector/together.rs` does them at once.
- `src/asm.rs`, `src/vop.rs`: x86's encodings.
- `src/better/`: a second version of a loop, or of a way through several functions, that runs often, made at leisure
  ([docs/interfaces.md](../../docs/interfaces.md), section 7).
- `src/maker.rs`: `Maker`, all of it with the settings of a machine. [`by-hand`](../by-hand) has it as [`runtime`](../runtime) uses it,
  with the instructions that are done in Rust.

## Which instructions cost a multiple of the others

What the runtime does for some form of an instruction whatever its registers hold is in [`left-to-runtime.txt`](left-to-runtime.txt), each with the reason.
`tests/left.rs` holds the list: an instruction that the decoder knows and that has no code, or no longer leaves the unit, fails it. What leaves
the unit for some numbers alone is in [docs/measurements.md](../../docs/measurements.md), "Which floating point still asks the runtime".

`examples/dear.rs` tells it for the code of real programs: what is done by the runtime, which pairs of exclusives keep all other vCPUs out,
and what takes 100 bytes of code or more, each with how often it is there. It translates every word, and what comes out
says it. A commit that makes a form dearer says how often that form is in real programs. A line of `pieces` has an offset and a length in a
file, in bytes, the address that this piece of code runs at, and the file:

    cargo run --release -p xlate --example dear < pieces

## Tests

- `tests/chip.rs` runs every recorded instruction case and compares it with what a real ARM chip did, then again
  with every access done by hand. It names the few accepted differences, and holds how many cases are translated.
- `tests/blocks.rs` runs recorded blocks of instructions, undisturbed and disturbed, some of them told at random which ways their
  branches go.
- `tests/integer.rs` runs the instructions of `src/integer.rs` against a plain model of them, with every combination of
  registers that have a home, that have none, and that are the same one, and interrupts them at every host instruction.
- `tests/flags.rs` has one instruction read the flags that another left, among them those that change NZCV alone, from all sixteen states of it and with every
  mask and rotation.
- `tests/functions.rs` runs functions that a C compiler made against the same ones in Rust.
- `tests/maps.rs` runs random programs of loops, calls and switches against the same ones translated one instruction at a time,
  and interrupts them at every host instruction.
- `tests/lone.rs` does the same with loops that sum numbers up, and has them go on in their middle with full upper halves.
- `tests/found.rs` translates code that was found on a machine from each of its words, and runs it as `tests/frames.rs` runs its
  own. The code stays out of the repository, so both tests are for whoever has some.
- `src/fp/tests.rs` runs short random programs of floating point, scalar and on vectors, in every mode of FPCR, and
  compares them with `soft` of [`by-hand`](../by-hand). `src/fp/tests/learnt.rs` does so with loops over numbers that x86 leaves to us, with
  interrupts, before and after their code has changed for it. `LEARNT=N` runs N of them, `LEARNT_FIRST=M` begins with number M. Each night,
  and with a change to `src/fp`, others run at length, as those of `tests/depends.rs` do.
- `tests/atomics.rs` runs several vCPUs on the same memory, and interrupts one at every host instruction.
- `tests/depends.rs` runs random programs with a load-exclusive, other accesses and its store-exclusive, and says where the value alone may not decide.
  Its head has what isn't in them. `DEPENDS=N` runs N pages of them, `DEPENDS_FIRST=M` begins with the page of number M. `cargo xtask slips` plants
  mistakes in the rule, which it has to find, and in the code of floating point for `learnt.rs`. Both run at length each night, and with a change to that rule (`.github/workflows/pairs.yml`).
- `tests/tags.rs` runs the recorded accesses with a tag in their base register, against the same without, and programs
  that meet tags as they go.
- `tests/better.rs` runs random loops, some with calls, in their second version against the same ones one instruction at a time, interrupts them
  at every host instruction and has every access fault. `BETTER=N` runs N of them, `BETTER_FIRST=M` begins with the one of number M * N, and
  `BETTER_SHOW=1` shows those that go wrong. `cargo test -p xlate --profile dist --test better -- --ignored --nocapture how_long` times the
  loops of `tests/better/loops.rs` in both versions.
- `src/asm/tests.rs` has a disassembler read back what the assembler wrote. It needs GNU binutils, on Linux.

All but the last run translated code, so they need an x86-64 host.
