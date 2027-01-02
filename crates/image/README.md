# image

A [`unit`](../unit) of translated code as bytes: `Image`. It is one run of them without a pointer or an address, so the translation
file has it as [`cache`](../cache) places it: its code, and packed beside that what its rows, maps and sources say. `join` makes one
of several that were made from one page, with the branches from one to the other going straight there.

What is here decides what the bytes of the translation file mean, and [`xlate`](../xlate) what is in them. So this crate depends on
`unit` alone, and a change to it has the file begin anew. What doesn't touch those bytes belongs elsewhere.

## Where things are

- `src/image.rs`: `Image`, its parts, and a unit made from it again.
- `src/side.rs`, `src/side/forms.rs`: the rows. `src/side/frequent.rs`: what most of them say, counted as [`cache`](../cache)'s README says. `src/maps.rs`: where registers are. `src/source.rs`: which words it was made from.
- `src/join.rs`: several as one.
- `src/reader.rs`: numbers and lists in bytes that may be anything. `src/sha256.rs`: the digest of the words.

## Tests

`cargo nextest run -p image`; [`cache`](../cache)'s own go through it all the time.
