# unit

The type `Unit`: a piece of translated code on its way from the translator to the cache and the monitor. It holds

- the x86 bytes, and which of them can be entered for which ARM instruction,
- which ARM words it was made from, so that it can be dropped when they change,
- its exits, which the cache links to other units,
- the places where an address is still to be filled in,
- the side table: for each range of host code the ARM instruction it does, and where that instruction's registers and
  flags are. A fault or an interrupt anywhere in the code becomes an exact ARM state through it.

A unit has no address in it but through a relocation or an exit, so the same bytes serve every address, every process and
the file on disk.

`notes` is what is known of how a page's code runs, and its form in the file.

The crate has no logic beside that but `Unit::check`, which refuses a unit that breaks these rules, and no dependencies.
[`xlate`](../xlate) makes units and [`cache`](../cache) places them. Section 5 of
[docs/interfaces/translator.md](../../docs/interfaces/translator.md) is the contract.
