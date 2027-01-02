# Documentation

For those who use Rootstock:

- [tested.md](tested.md): what a host needs, and what has run on which CPU
- [limits.md](limits.md): what doesn't work, or not well
- [windows.md](windows.md): Windows 11 as a host
- [qemu.md](qemu.md): Rootstock in QEMU, built and started by hand
- [CHANGELOG.md](../CHANGELOG.md): what each release brought. Beside the [versions](https://github.com/steelbrain/rootstock/releases) there is a nightly of each
  day with a change, which stays for two weeks, and a weekly, which stays for good. Each comes with its complete source

For those who change it:

- [AGENTS.md](../AGENTS.md): the rules
- [plan.md](plan.md): what is built, proven, decided and open
- [speed.md](speed.md): how fast whole programs are, and what the monitor takes of the host's memory
- [differences.md](differences.md): how Rootstock knowingly differs from an ARM CPU
- [suspend.md](suspend.md): how a machine is suspended and goes on, and what is to happen when the host sleeps
- [interfaces/](interfaces/README.md): how the parts meet, and the rules that keep the translation correct. A page for each part, which its README lists
- [arm64-host/](arm64-host/README.md): how it works on an arm64 host
- [measurements/](measurements/README.md): what was measured and tried, also what gained nothing. A page for each subject, which its README lists

`interfaces.md`, `measurements.md` and `arm64-host.md` only say on which page a section of theirs is now.

Each crate in [crates/](../crates) has a README of its own.
