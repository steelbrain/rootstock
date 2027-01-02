# state

The guest's CPU as translated code sees it.

- `Vcpu`: its registers in memory, in three parts. A program's code can write the first, read the second, and has no
  address for the third.
- `Plan`: which x86 register holds which ARM register while code runs. Eight of the 32 general registers have one
  everywhere, three more by each unit's choice, and 13 of the 32 vector registers, or 29 where the CPU has AVX-512. The
  others stay in memory.
- `Flags`, `to_arm`, `to_eflags`: the forms ARM's NZCV takes, as x86's flags after a comparison are not ARM's.
- `Features`: what a host's CPU has beyond the least that is asked.

The offsets and the plan are built into every unit, so a change here changes all translated code. Section 3 of
[docs/interfaces/state.md](../../docs/interfaces/state.md) gives the reasons for the layout.

## Where the 16 general registers of x86-64 go

| x86-64 | macOS | Linux | why it is no home for good |
|---|---|---|---|
| `rdi` `rsi` `rbx` `r12` to `r15` | X0 X1 X8 X9 X19 X20 X30 | X0 X1 X2 X19 X20 X21 X30 | it is one |
| `r11` | SP | SP | it is one |
| `r8` `r9` `r10` | what the unit uses most of the rest | the same | empty where units meet, as no unit knows what the next one wants |
| `rax` `rcx` `rdx` | free inside one ARM instruction | the same | an access whose registers have no home needs all three. The flags' saved form, division and compare-and-swap ask for `rax`, shifts for `rcx`, long products and the second half of a pair for `rdx` |
| `rbp` | the vCPU's state | the same | below |
| `rsp` | the return stack | the same | below |

One more home would take 2.1 % of the x86-64 instructions away in a JavaScript engine's C++ (Bun's `JSON.parse` and
`stringify`, by count of what runs), two 3.7 %. What each way to get one costs:

- **The state's pointer in a segment base.** x86-64 has no short offset without a base register, so an access to the
  state is nine bytes long and not four. There are 494 for 1,000 ARM instructions, which is a quarter more code.
- **`rsp` for a value.** Every interrupt and fault switches stacks, so none of them minds. But `call` and `ret` need it,
  and without them the CPU has to guess each return like any other indirect jump. To lend it out between calls takes 90
  loads and stores for the 59 that it saves. In loops without a call 0.6 % of the instructions would be left to win.
- **`rdx` for a unit's own.** It would have to be given back wherever an instruction needs the third scratch register.
