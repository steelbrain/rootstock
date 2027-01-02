# Working on Rootstock

Rules for whoever changes this repository, people and AI agents alike. The maintainer's word overrides them.

Rootstock is a general-purpose way to run arm64 and arm64e software, unmodified, on CPUs that can't run it by themselves: on x86-64,
through an arm64 to x86-64 translator of its own, and arm64e on plain arm64 hosts, whose CPUs lack what Apple's have. It takes single
programs and whole systems. Linux and macOS (26, 27 and later), Apple's kernel and libraries included, are what it is tested with;
nothing in it may be right for one system only.

For a whole system a small program, the monitor, is the only program in a KVM virtual machine: on x86-64 it runs in ring 0, holds the
translator, and fills the CPU's real page tables from the guest's own. QEMU stays outside, for the devices. The target is
native speed: as fast as the same program built for the host's CPU.

Read these before you change code:

- [docs/interfaces/](docs/interfaces/README.md): the contract between the crates, and the rules that keep
  the translation correct.
- [docs/arm64-host/](docs/arm64-host/README.md): how the same code runs on an arm64 host, if you work on that.
- [docs/plan.md](docs/plan.md): what is proven and where, what is decided and why, what is open.
  [docs/differences.md](docs/differences.md): how Rootstock knowingly differs from an ARM CPU.
- [docs/measurements/](docs/measurements/README.md): where the time goes, and what was tried and gained nothing. Look there before you
  try to make something faster.
- The `README.md` of each crate that you change: how to test and measure it.

## Priorities

1. **Correct.** A wrong answer is never traded for a fast one.
2. **Working end to end.** Get the thinnest complete path running first, then widen it.
3. **Fast.** The target is native speed. Design the data layout and the hot path for it from the
   start; tune by measurement.
4. **Simple.** No option, abstraction or dependency without a use today.

## Checking a change

```sh
cargo xtask check
```

It needs [cargo-nextest](https://nexte.st) and runs, side by side and each in a target directory of its own under `target/`: rustfmt;
clippy for the host, for Linux on x86-64 and on arm64, for a Mac, and, for every `#![no_std]` crate, for the bare CPU; the tests; the
docs; and the manifest checks. Several machines can share it: `--part 1/3`, `2/3` and `3/3` are the whole check together. Every commit
that changes code passes it. Never loosen a check to get past it: fix the code, or change the rule in a commit that says why.

A change to text alone, `.md` files without a Rust example in them, waits for none of this: check its links and what it claims, and land it.

While working, `cargo nextest run -p <crate>` is quicker, and `cargo xtask check --lints` is every step that only
compiles or reads.

The check starts no virtual machine, as few hosts allow it. Some changes need more than it:

| a change to | also passes |
|---|---|
| the monitor, or a crate that is built into it | `cargo xtask vm` and `cargo xtask vm --checks`, on x86-64 Linux with `/dev/kvm`. The second has the monitor compare what it holds with the guest's own page tables and code as it runs |
| what [`order-tests.paths`](crates/monitor/order-tests.paths) names: when a vCPU may run which code | the check with 3,000 random orders of each history, as is the default. Where nothing of it changed, `ORDERS=2000` will do |
| what runs on arm64 hosts: `inplace`, `monitor-arm64`, the arm64 half of `run-user` | `cargo xtask arm64 HOST`, where `ssh HOST` reaches an arm64 Linux with `/dev/kvm` and QEMU |

The tests that start Linux need `ROOTSTOCK_LINUX`, a directory with kernels, and are left out without it:
[crates/run-vm](crates/run-vm/README.md#tests). If you have no such host, say in the pull request which of these didn't run.

The ARM programs in `crates/bare` say what a machine must do, each with a recording of what an Apple chip
did. After changing one, run `cargo xtask referee --record NAME` on an ARM Mac and commit both.

## Where things are

| what | where |
|---|---|
| the crates, and what each owns | `crates/`, [docs/interfaces/README.md](docs/interfaces/README.md) section 2 |
| `cargo xtask` | `xtask/`, which takes no dependencies |
| lints, profiles and every external dependency's version | `Cargo.toml` |
| compiler flags and the build cache | `.cargo/config.toml`, `scripts/rustc-wrapper` |
| time limits of tests, and which run alone | `.config/nextest.toml` |
| real programs that are run and timed on ARM and here | `scripts/programs/` |
| the kernels and first programs of the Linux that `cargo xtask vm` starts | `scripts/linux/` |
| Arm's instruction table, which the decoder is tested against | `spec/` |
| what GitHub runs | `.github/workflows/` |

To add a crate, make `crates/<name>` with a package of the same name, inherit the
`[workspace.package]` fields, and add `[lints] workspace = true`. Give it a `README.md`: what it is for,
how to use and test it, and where things are. The workspace takes every directory of `crates/`.

## Code

- **Rust.** Another language needs a reason the platform forces, written beside the code.
- **Errors are values.** Outside tests, code does not unwrap, expect or panic. An error says what
  was attempted and on what.
- **`assert!` guards an invariant** whose failure means our own state is wrong. In the monitor it ends
  in the one crash function: log, tell the VMM, halt. What the guest does is never an invariant.
- **Unsafe code** is welcome where it buys measured speed or reaches the platform. Keep it in small
  modules behind a safe interface, one operation to a block, each with a `// SAFETY:` comment that
  states why it holds. A module whose every statement is unsafe for one and the same reason may
  `#![expect(clippy::multiple_unsafe_ops_per_block, reason = "...")]`; the comments stay.
- **Hot paths** don't allocate, lock, format or make system calls unless a comment says why they
  must. Name a hot path as one in its module's docs.
- **Dependencies** are declared in the root `Cargo.toml` with a comment saying what each is for.
  Turn off default features that aren't used.
- **Tests** sit beside the code and are named for the behaviour they hold. A bug fix comes with the
  test that would have caught it.
- **Comments** say why, not what. No dead or commented-out code, and no TODOs: open work goes in
  `docs/plan.md`.

## What stays out

- No Apple code, dumps, or anything translated or recorded from it, in the repository or its tests.
- No code copied from GPL or unlicensed projects. From a permissively licensed one only with its
  notice, named in the commit.
- No names of machines or people, no paths and addresses of anyone's own, no passwords or keys, in any text. Nor what a user's log says.

## Performance claims

- Measure the `dist` profile (`cargo build --profile dist`), which is what users get. `release` is
  for quick rebuilds and profiling.
- `cargo xtask case` times the slow cases of real systems, each as a small program, in turns with another monitor's file
  (`--before MONITOR`). `cargo xtask speed` compares translated programs with the CPU's own. Take the case that shows the slowness,
  or add one, before you start whole systems to measure.
- Record the command, the machine, the date, and the numbers before and after, in the commit.
- An optimization that shows no gain is not merged. What it was and what it gave goes into docs/measurements/.

## Working in parallel

- Split work along crate and module boundaries, and settle the interface between the parts first. A
  change to docs/interfaces/ is a commit of its own, read by whoever works on either side of the call.
- Nobody waits for another's real part: build against a stand-in made from the interface.
- Each agent works in its own git worktree, on its own branch, and changes only the files its part
  covers.
- Run independent builds, tests and investigations at the same time.

## Git

- `master` is the default branch, and what is published. Work lands on `development`, and each landing is pushed to both, so they
  are the same commit. Nothing is committed to `master` alone.
- From outside, fork and open a pull request against `master`.
- Land by rebasing onto `development` and fast-forwarding it: no merge commits. Land each change as soon as what it needs has
  passed. It doesn't wait for unrelated ones.
- Stage explicit paths. The repository is public: what lands is read by strangers, messages included.
- A subject is an emoji code and an imperative line of at most 72 characters (`:new:` a feature,
  `:bug:` a fix, `:racehorse:` speed, `:memo:` docs, `:white_check_mark:` tests, `:art:` structure,
  `:arrow_up:` a dependency). The body says why.
- In each clone, run `git config filter.lockfile.clean scripts/clean-lockfile` once. A Cargo config
  above the checkout may add `[[patch.unused]]` entries to `Cargo.lock`, and the filter keeps them
  out of commits.

## Docs

Change the docs in the same commit as the code they describe. They state what is true now; history
belongs in git.

- **The README stays lean**: what Rootstock is, what it runs, how to try it, and links. It changes when one of those does. It is no list
  of finds: a limit, a number, a tested CPU, a date or a version's fault never goes there.
- **The depth is in `docs/`**, each fact on the one page of its subject: [docs/README.md](docs/README.md) lists the pages. A limit goes to
  [docs/limits.md](docs/limits.md), a CPU that something ran on to [docs/tested.md](docs/tested.md), a measurement to docs/measurements/. Mend the
  page's old sentence rather than add one behind it, and take out what is no longer so.
- **A page that gets too big is split**, by subject, into pages that docs/README.md lists. Beyond some 6,000 words it is too big.

What a user notices, a new ABI number of the monitor included, gets a line under "Unreleased" in [CHANGELOG.md](CHANGELOG.md), in the same commit.
