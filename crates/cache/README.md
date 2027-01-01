# cache

Keeps translated code in memory: it places units, finds them, links them to one another, drops them, and uses their
space again once no vCPU can still be inside.

What makes that hard is that ARM code changes while other vCPUs run it. The cache's answer:

- A unit is dropped by cutting every way into it first: links, then its entries in the lookup table, of which there is one
  for each context, then the unit itself.
- Code belongs to no program: it is known by its page and the address it is mapped at, and all that have the page there have the
  same. A vCPU goes there only after a walk of its own through the ARM tables, since the last `TLBI`. That it has done so is a
  mark that the gate in front of a unit asks for, so a `TLBI` takes marks and leaves the code and what leads to it.
- Each drop gets a `Moment`. A vCPU calls `quiet` whenever it is outside translated code, and a unit's memory is used
  again only after every vCPU has been quiet since. `passed` tells whether that is so. A `dsb`
  waits for less, `let_go`: that nobody is in translated code who has not been quiet since. A vCPU says by `go_in` and
  `come_out` whether it is there, and asks each time it goes in whether it has `missed` a moment that was waited for.
- A unit made from bytes that were read before a drop is refused, and its maker starts again.
- When there is no room, pages are dropped, a 64th of the memory at a time: those that have slept for longest. How often a page
  runs is known to nobody, as no unit counts that. So pages are put to sleep before the memory is full, and those that run wake.
  Of those that come back after they went, most go first again (`src/trial.rs`): so who goes round more than fits keeps most of it.
  For a unit that is longer than any piece that is free, only what lies next to each other goes (`src/stretch.rs`).

The [crate's documentation](src/lib.rs) has the calls in the order a vCPU makes them, and rules 3 to 6 of
[docs/interfaces.md](../../docs/interfaces.md), section 9, say why.

It works on two areas of memory for each exception level that its user maps, and uses no operating system.

## Where things are

- `src/lib.rs`: `Cache` and all its calls. `src/moments.rs`: who has let go of what.
- `src/area.rs`, `src/extents.rs`, `src/chunks.rs`, `src/queue.rs`: memory for code, tables and records. `src/lock.rs`: the lock. `src/look.rs`: one look into a tree in place of two.
- `src/placed.rs`: what a vCPU reads without the lock, of the unit that it leaves and of the one it goes to.
- `src/listed.rs`: which of its units' entries a page's list has, and how the others are found.
- `src/fresh.rs`: what a vCPU does before it runs code that another one has written.
- `src/runs.rs`: which vCPU may enter which page, by `src/marks.rs`.
- `src/breaks.rs`: where vCPUs have breakpoints in registers, in front of which units for debuggers end.
- `src/regions.rs`: units with words of several pages, for whoever has the marks of all of them.
- `src/x86.rs`: the few x86 bytes the cache writes itself. `src/guesses.rs`: what branches to an address in a register remember. A unit as
  bytes is in [`image`](../image).
- `src/pages.rs`: pages of code without a space, by number, and `src/pages/`: the indexes that find them without a lock. docs/interfaces.md, section 12.8.
- `src/ways.rs`: which ways the conditional branches of a page take, by where vCPUs stop (`src/stops.rs`) and by the units' exits.
- `src/frames.rs`: what is known of a few frames, and an answer without the lock for all others.
- `src/store.rs`: the form in which units are kept in a file. `src/store/kept.rs`: that file while a machine runs: what it
  had at the start, what is on its way there, and the units at hand of both. What the file is and who writes it, a host
  says. `src/store/ring.rs`: where batches lie in it. `src/store/table.rs`: the index of the pages in it.

## Counting what rows say

A row of a unit takes one byte if its form is among the 252 most frequent ones of `crates/image/src/side/frequent.rs`, two if it is one of the 512
others there, and five if not. When the translator changes what it makes, other forms become frequent: while that happens daily, the table gets old, so it
is counted anew before each package that users get, and not after each landing. A test of `xlate` fails if so few rows have one byte that it can't be age
alone (`most_rows_have_a_form_that_takes_one_byte`). The file has to be one that a monitor with the table of this very commit has written:

```sh
cargo run --release -p cache --example forms FILE > new.rs && mv new.rs crates/image/src/side/frequent.rs
```

It says how many rows either table has, and prints lengths and flags of instructions' code, nothing of the programs that were translated.

## Tests and speed

`src/model.rs` runs random calls from several threads against a plain model: in a cache for some tens of units, and in ones that stay
full of units of all sizes. Now and then all threads stand still, and `src/books.rs` compares what the cache keeps about its memory with
what lies there. `src/tests/growth.rs` does each thing in a cache
with 64 others and in one with 512, and fails if it takes more than half as many steps again: the CPU's count of this
thread's instructions, so it needs Linux and a machine that lets it count. Whatever new is done to a cache gets a line there. Speed, with the amount of code that a
macOS start has:

```sh
cargo timed -p cache --bench cache
```

`cargo timed` is `cargo bench` with the profile that users get, and without the cache's comparisons that its and the monitor's tests ask for:
with them a new unit costs six times as much to pack. A benchmark that was built with them says so and stops.

With `-- full` it only times a store that stays full while four threads run, link and place more code than it holds.
With `-- kept` it only times what each new unit costs on its way to the translation file.

`--bench pages` times what a page from the translation file costs a vCPU, alone and with three others that do the same.

`--bench again` counts instead: how many units a start has to make anew after one that was ended without a word, for a
start of macOS's size.

`--bench table` fills a translation file, of `TABLE_GIB` GiB, and times what a page costs that goes there, one that the file
has or doesn't have, and the next start. `TABLE_CASE=full` shows what goes from a full one,
`TABLE_CASE=notes` how much a round over all pages reads of what is known of them, and `TABLE_FILE=PATH` does the first with a file on a disk.
