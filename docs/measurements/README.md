# Measurements

What was measured or tried, and what it decided: among it what was built and left out, so that nobody has to try it twice. [plan.md](../plan.md) has the goals and where they stand.

**Each number was true at its commit, on its machine, on its day**, and says which where that is known. Nobody has repeated them for this page. The translator and the monitor have changed since, mostly for the better, so take a share or an order of size from
here and not today's speed. For that run `cargo xtask speed` ([what it needs](../../crates/speed/README.md)). "Quiet" is a machine with nothing else to do; many were not. `dist` is the profile that users get.

| Page | What is on it |
|---|---|
| [better-code.md](better-code.md) | Registers of a unit, second rounds for hot code, vector code |
| [instructions.md](instructions.md) | x86-64 instructions for each of ARM, beside a native build and another translator; flags, calls and returns |
| [where-code-lies.md](where-code-lies.md) | What a unit takes in, the order of code in memory, large pages, what a CPU guesses |
| [floating-point.md](floating-point.md) | Which operations still ask the runtime, and what that costs |
| [processes.md](processes.md) | System calls, forks and page faults; a program at another address; a build of many short processes |
| [macos.md](macos.md) | Where its programs wait, how it started, what its kernel asks of the CPU |
| [monitor.md](monitor.md) | Page faults, the translation file, a suspended machine's memory |
| [hosts.md](hosts.md) | KVM beside the Windows Hypervisor Platform; what an arm64 host could still win |
