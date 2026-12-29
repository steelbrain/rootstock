use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use a64_tests::random::Random;
use unit::BEGINS_AT;

use super::shorten::SHORT_LOOP;
use super::*;
use crate::vop::*;

const SCRATCH: [u8; 3] = [13, 14, 15];
const R8: Gpr = Gpr(8);
const RSI: Gpr = Gpr(6);
const GENERAL: [Width; 2] = [Width::B32, Width::B64];
const WIDTHS: [Width; 4] = [Width::B8, Width::B16, Width::B32, Width::B64];

fn name(width: Width, register: Gpr) -> String {
    const OLD: [&str; 8] = ["ax", "cx", "dx", "bx", "sp", "bp", "si", "di"];
    let n = usize::from(register.0);
    match (OLD.get(n), width) {
        (Some(old), Width::B8) if n < 4 => format!("{}l", &old[..1]),
        (Some(old), Width::B8) => format!("{old}l"),
        (Some(old), Width::B16) => (*old).to_string(),
        (Some(old), Width::B32) => format!("e{old}"),
        (Some(old), Width::B64) => format!("r{old}"),
        (None, Width::B8) => format!("r{n}b"),
        (None, Width::B16) => format!("r{n}w"),
        (None, Width::B32) => format!("r{n}d"),
        (None, Width::B64) => format!("r{n}"),
    }
}

fn address(m: Mem) -> String {
    let base = name(Width::B64, m.base);
    let index = m.index.map_or(String::new(), |(index, scale)| {
        format!("+{}*{}", name(Width::B64, index), 1 << scale)
    });
    let disp = match m.disp {
        0 if m.base.0 & 7 != 5 => String::new(),
        disp if disp < 0 => format!("-{:#x}", disp.unsigned_abs()),
        disp => format!("+{disp:#x}"),
    };
    format!("[{base}{index}{disp}]")
}

fn sized_address(size: &str, m: Mem) -> String {
    format!("{size} PTR {}", address(m))
}

fn operand(width: Width, rm: Rm) -> String {
    let size = match width {
        Width::B8 => "BYTE",
        Width::B16 => "WORD",
        Width::B32 => "DWORD",
        Width::B64 => "QWORD",
    };
    match rm {
        Rm::Reg(register) => name(width, register),
        Rm::Mem(m) => sized_address(size, m),
    }
}

fn hex(width: Width, value: i32) -> String {
    match width {
        Width::B8 => format!("{:#x}", value as u8),
        Width::B16 => format!("{:#x}", value as u16),
        Width::B32 => format!("{value:#x}"),
        Width::B64 => format!("{:#x}", i64::from(value)),
    }
}

/// Memory operands with every shape the encoding treats differently.
fn memories() -> Vec<Mem> {
    let mut all = Vec::new();
    for base in (0..16).map(Gpr) {
        for disp in [0, 8, -128, 127, 128, -129, i32::MAX, i32::MIN] {
            all.push(Mem::at(base, disp));
        }
        for index in (0..16).map(Gpr).filter(|&index| index != RSP) {
            all.push(Mem::indexed(base, index, base.0 & 3, 0));
            all.push(Mem::indexed(base, index, index.0 & 3, -8));
        }
    }
    all
}

fn registers() -> impl Iterator<Item = Gpr> {
    (0..16).map(Gpr)
}

fn operands() -> Vec<Rm> {
    let memories = memories().into_iter().step_by(7).map(Rm::Mem);
    registers().map(Rm::Reg).chain(memories).collect()
}

struct Listing {
    asm: Asm,
    expected: Vec<(u32, String)>,
}

impl Listing {
    fn add(&mut self, text: impl Into<String>, emit: impl FnOnce(&mut Asm)) {
        self.expected.push((self.asm.position(), text.into()));
        emit(&mut self.asm);
    }
}

fn moves(l: &mut Listing) {
    for m in memories() {
        let text = address(m);
        l.add(format!("mov rax,QWORD PTR {text}"), |a| {
            a.mov(Width::B64, RAX, m);
        });
        l.add(format!("lea r8d,{text}"), |a| a.lea(Width::B32, R8, m));
    }
    for rm in operands() {
        for to in registers() {
            let wide = name(Width::B64, to);
            let half = name(Width::B32, to);
            if rm != Rm::Reg(to) {
                let text = format!("mov {wide},{}", operand(Width::B64, rm));
                l.add(text, |a| a.mov(Width::B64, to, rm));
            }
            let text = format!("mov {half},{}", operand(Width::B32, rm));
            l.add(text, |a| a.mov(Width::B32, to, rm));
            for (from, zero, sign) in [
                (Width::B8, "movzx", "movsx"),
                (Width::B16, "movzx", "movsx"),
            ] {
                let source = operand(from, rm);
                l.add(format!("{zero} {half},{source}"), |a| {
                    a.zero_extend(from, to, rm);
                });
                l.add(format!("{sign} {half},{source}"), |a| {
                    a.sign_extend(Width::B32, from, to, rm);
                });
                l.add(format!("{sign} {wide},{source}"), |a| {
                    a.sign_extend(Width::B64, from, to, rm);
                });
            }
            let text = format!("movsxd {wide},{}", operand(Width::B32, rm));
            l.add(text, |a| a.sign_extend(Width::B64, Width::B32, to, rm));
        }
        if let Rm::Mem(m) = rm {
            for width in WIDTHS {
                for from in registers() {
                    let text = format!("mov {},{}", operand(width, rm), name(width, from));
                    l.add(text, |a| a.store(width, m, from));
                }
                let text = format!("mov {},{}", operand(width, rm), hex(width, -2));
                l.add(text, |a| a.store_imm(width, m, -2));
            }
        }
    }
    for to in registers() {
        let (wide, half) = (name(Width::B64, to), name(Width::B32, to));
        l.add(format!("mov {half},0xffffffff"), |a| {
            a.mov_imm(to, 0xffff_ffff);
        });
        l.add(format!("mov {wide},0xffffffff80000000"), |a| {
            a.mov_imm(to, 0xffff_ffff_8000_0000);
        });
        l.add(format!("movabs {wide},0x100000000"), |a| {
            a.mov_imm(to, 1 << 32);
        });
        l.add(format!("mov {},0x8001", name(Width::B16, to)), |a| {
            a.insert16(to, 0x8001);
        });
        l.add(format!("bswap {half}"), |a| a.bswap(Width::B32, to));
        l.add(format!("bswap {wide}"), |a| a.bswap(Width::B64, to));
        for index in registers().filter(|&index| index != RSP) {
            let text = format!("lea {wide},[{}*8+0x0]", name(Width::B64, index));
            l.add(text, |a| a.lea_scaled(Width::B64, to, index, 3));
        }
    }
}

const CONDITIONS: [(Cc, &str); 16] = [
    (Cc::O, "o"),
    (Cc::No, "no"),
    (Cc::B, "b"),
    (Cc::Ae, "ae"),
    (Cc::E, "e"),
    (Cc::Ne, "ne"),
    (Cc::Be, "be"),
    (Cc::A, "a"),
    (Cc::S, "s"),
    (Cc::Ns, "ns"),
    (Cc::P, "p"),
    (Cc::Np, "np"),
    (Cc::L, "l"),
    (Cc::Ge, "ge"),
    (Cc::Le, "le"),
    (Cc::G, "g"),
];

fn arithmetic(l: &mut Listing) {
    const ALU: [(Alu, &str); 8] = [
        (Alu::Add, "add"),
        (Alu::Or, "or"),
        (Alu::Adc, "adc"),
        (Alu::Sbb, "sbb"),
        (Alu::And, "and"),
        (Alu::Sub, "sub"),
        (Alu::Xor, "xor"),
        (Alu::Cmp, "cmp"),
    ];
    for rm in operands() {
        for width in WIDTHS {
            let there = operand(width, rm);
            for (op, text) in ALU {
                for register in [RAX, RSI, Gpr(13)] {
                    let here = name(width, register);
                    l.add(format!("{text} {here},{there}"), |a| {
                        a.alu(width, op, register, rm);
                    });
                    if let Rm::Mem(m) = rm {
                        l.add(format!("{text} {there},{here}"), |a| {
                            a.alu_to(width, op, m, register);
                        });
                        if op != Alu::Cmp {
                            l.add(format!("lock {text} {there},{here}"), |a| {
                                a.lock_alu(width, op, m, register);
                            });
                        }
                    }
                }
                for value in [1, -128, 0x1234] {
                    l.add(format!("{text} {there},{}", hex(width, value)), |a| {
                        a.alu_imm(width, op, rm, value);
                    });
                }
            }
            l.add(format!("test {there},{}", name(width, RSI)), |a| {
                a.test(width, rm, RSI);
            });
            l.add(format!("test {there},{}", hex(width, 0x81)), |a| {
                a.test_imm(width, rm, 0x81);
            });
            l.add(format!("not {there}"), |a| a.not(width, rm));
        }
        for width in GENERAL {
            let there = operand(width, rm);
            let here = name(width, R8);
            l.add(format!("bt {there},0x1f"), |a| a.bit(width, rm, 31));
            l.add(format!("imul {here},{there}"), |a| a.imul(width, R8, rm));
            for (op, text) in [
                (Wide::Mul, "mul"),
                (Wide::Imul, "imul"),
                (Wide::Div, "div"),
                (Wide::Idiv, "idiv"),
            ] {
                l.add(format!("{text} {there}"), |a| a.wide(width, op, rm));
            }
            for (op, text) in [
                (Count::Ones, "popcnt"),
                (Count::TrailingZeros, "tzcnt"),
                (Count::LeadingZeros, "lzcnt"),
            ] {
                l.add(format!("{text} {here},{there}"), |a| {
                    a.count(width, op, R8, rm);
                });
            }
            l.add(format!("rorx {here},{there},0x7"), |a| {
                a.rorx(width, R8, rm, 7);
            });
            for (op, text) in [
                (Shift::Shl, "shlx"),
                (Shift::Shr, "shrx"),
                (Shift::Sar, "sarx"),
            ] {
                let by = name(width, Gpr(9));
                l.add(format!("{text} {here},{there},{by}"), |a| {
                    a.shift_by(width, op, R8, rm, Gpr(9));
                });
            }
            l.add(format!("andn {here},{},{there}", name(width, RSI)), |a| {
                a.andn(width, R8, RSI, rm);
            });
            for (on, text) in CONDITIONS {
                l.add(format!("cmov{text} {here},{there}"), |a| {
                    a.cmov(width, on, R8, rm);
                });
            }
        }
        l.add(format!("mulx r8,rcx,{}", operand(Width::B64, rm)), |a| {
            a.mulx(R8, RCX, rm);
        });
        for width in WIDTHS {
            let to = if width == Width::B64 { "r8" } else { "r8d" };
            l.add(format!("crc32 {to},{}", operand(width, rm)), |a| {
                a.crc32c(width, R8, rm);
            });
        }
    }
    for register in registers() {
        for width in WIDTHS {
            let here = name(width, register);
            for (op, text) in [
                (Shift::Rol, "rol"),
                (Shift::Ror, "ror"),
                (Shift::Shl, "shl"),
                (Shift::Shr, "shr"),
                (Shift::Sar, "sar"),
            ] {
                l.add(format!("{text} {here},0x5"), |a| {
                    a.shift(width, op, register, 5);
                });
                l.add(format!("{text} {here},cl"), |a| {
                    a.shift_cl(width, op, register);
                });
            }
            l.add(format!("neg {here}"), |a| a.neg(width, register));
        }
        for (on, text) in CONDITIONS {
            l.add(format!("set{text} {}", name(Width::B8, register)), |a| {
                a.set(on, register);
            });
        }
    }
}

fn atomics_and_control(l: &mut Listing) {
    for m in memories().into_iter().step_by(3) {
        for width in WIDTHS {
            let there = operand(width, m.into());
            for register in registers() {
                let here = name(width, register);
                l.add(format!("xchg {there},{here}"), |a| {
                    a.xchg(width, m, register);
                });
                l.add(format!("lock xadd {there},{here}"), |a| {
                    a.lock_xadd(width, m, register);
                });
                l.add(format!("lock cmpxchg {there},{here}"), |a| {
                    a.lock_cmpxchg(width, m, register);
                });
            }
        }
        l.add(format!("lock cmpxchg16b XMMWORD PTR {}", address(m)), |a| {
            a.lock_cmpxchg16b(m);
        });
        let quad = operand(Width::B64, m.into());
        l.add(format!("push {quad}"), |a| a.push(m));
        l.add(format!("jmp {quad}"), |a| a.jump_to(m));
        l.add(format!("call {quad}"), |a| a.call_to(m));
        let double = operand(Width::B32, m.into());
        l.add(format!("ldmxcsr {double}"), |a| a.load_mxcsr(m));
        l.add(format!("stmxcsr {double}"), |a| a.store_mxcsr(m));
    }
    for register in registers() {
        let here = name(Width::B64, register);
        l.add(format!("push {here}"), |a| a.push(register));
        l.add(format!("pop {here}"), |a| a.pop(register));
        l.add(format!("jmp {here}"), |a| a.jump_to(register));
        l.add(format!("call {here}"), |a| a.call_to(register));
    }
    l.add("cdq", |a| a.sign_to_rdx(Width::B32));
    l.add("cqo", |a| a.sign_to_rdx(Width::B64));
    l.add("lahf", |_| ());
    l.asm.byte(0x9f);
    l.add("cmc", Asm::invert_carry);
    l.add("stc", Asm::set_carry);
    let scratch = Mem::state(offset_of!(Cpu, scratch));
    l.add(
        format!("lock not {}", operand(Width::B32, scratch.into())),
        Asm::barrier,
    );
    l.add("pause", Asm::pause);
    l.add("rdtsc", Asm::rdtsc);
    l.add("lfence", Asm::wait_for_all);
    l.add("stac", |a| a.user_access(true));
    l.add("clac", |a| a.user_access(false));
    l.add("ret", Asm::ret);
    for (on, text) in CONDITIONS {
        // Over itself and one byte more.
        let after = l.asm.position() + 2;
        l.add(format!("j{text} {:#x}", after + 1), |a| {
            let jump = a.skip_if(on);
            a.pad(1);
            a.land(jump);
        });
        l.expected.push((after, "nop".to_string()));
        l.add(format!("j{text} 0x4"), |a| {
            let jump = a.jump_if(on);
            a.aim(jump, 4);
        });
    }
    let after = l.asm.position() + 2;
    l.add(format!("jrcxz {after:#x}"), |a| {
        let jump = a.skip_if_rcx_zero();
        a.land(jump);
    });
    l.add("jmp 0x4", |a| {
        let jump = a.jump();
        a.aim(jump, 4);
    });
    l.add("call 0x4", |a| {
        let jump = a.call();
        a.aim(jump, 4);
    });
}

fn vectors(l: &mut Listing) {
    const PADDQ: Vop = Vop::new(1, 1, 0xd4, false, Some(true));
    const PSHUFB: Vop = Vop::new(1, 2, 0x00, false, Some(false));
    const PALIGNR: Vop = Vop::new(1, 3, 0x0f, false, Some(false));
    const SHIFT_QUAD: Vop = Vop::new(1, 1, 0x73, false, Some(true));
    const MOVUPS_STORE: Vop = Vop::new(0, 1, 0x11, false, Some(false));
    const UCOMISD: Vop = Vop::new(1, 1, 0x2e, false, Some(true));
    const TO_VECTOR: Vop = Vop::new(1, 1, 0x6e, false, Some(false));
    const FROM_VECTOR: Vop = Vop::new(1, 1, 0x7e, false, Some(false));
    for to in (0..32).map(Xmm) {
        for a in (0..32).map(Xmm) {
            let b = Xmm(to.0 ^ a.0 ^ 21);
            let (t, x, y) = (to.0, a.0, b.0);
            l.add(format!("vpaddq xmm{t},xmm{x},xmm{y}"), |s| {
                s.vector(PADDQ, to, a, b);
            });
            l.add(format!("vpshufb xmm{t},xmm{x},xmm{y}"), |s| {
                s.vector(PSHUFB, to, a, b);
            });
            l.add(format!("vpalignr xmm{t},xmm{x},xmm{y},0x3"), |s| {
                s.vector_imm(PALIGNR, to, a, b, 3);
            });
            l.add(format!("vpsrlq xmm{t},xmm{x},0x9"), |s| {
                s.vector_shift(SHIFT_QUAD, 2, to, a, 9);
            });
            l.add(format!("vucomisd xmm{t},xmm{x}"), |s| {
                s.vector_flags(UCOMISD, to, a);
            });
        }
        for general in registers() {
            let t = to.0;
            for (width, name_, text) in [
                (Width::B32, name(Width::B32, general), "vmovd"),
                (Width::B64, name(Width::B64, general), "vmovq"),
            ] {
                l.add(format!("{text} xmm{t},{name_}"), |s| {
                    s.vector_from(TO_VECTOR, width, to, Xmm(0), general);
                });
                l.add(format!("{text} {name_},xmm{t}"), |s| {
                    s.general_from_reg(FROM_VECTOR, width, general, to);
                });
            }
        }
    }
    for v in [2, 11, 20, 30].map(Xmm) {
        let n = v.0;
        // EVEX names the size of the elements, though all of them move.
        let sized = if n < 16 { "" } else { "64" };
        for m in memories() {
            let there = sized_address("XMMWORD", m);
            l.add(format!("vmovdqa{sized} xmm{n},{there}"), |s| {
                s.vector_load(v, m);
            });
            l.add(format!("vmovdqu{sized} xmm{n},{there}"), |s| {
                s.vector_load_all(v, m);
            });
            l.add(format!("vmovdqu{sized} {there},xmm{n}"), |s| {
                s.vector_store_all(m, v);
            });
        }
        for rm in operands() {
            let there = operand(Width::B64, rm);
            l.add(format!("vmovq xmm{n},{there}"), |s| s.low_from(v, rm));
            l.add(format!("vpinsrq xmm{n},xmm{n},{there},0x1"), |s| {
                s.insert_high(v, rm);
            });
        }
        for register in registers() {
            let here = name(Width::B64, register);
            l.add(format!("vmovq {here},xmm{n}"), |s| s.low_half(register, v));
            l.add(format!("vpextrq {here},xmm{n},0x1"), |s| {
                s.high_half(register, v);
            });
        }
    }
    for m in memories() {
        let there = sized_address("XMMWORD", m);
        for register in [1, 9, 17, 25].map(Xmm) {
            let r = register.0;
            l.add(format!("vpaddq xmm{r},xmm2,{there}"), |s| {
                s.vector(PADDQ, register, Xmm(2), m);
            });
            l.add(format!("vmovups {there},xmm{r}"), |s| {
                s.vector_store(MOVUPS_STORE, m, register);
            });
        }
    }
}

/// Whether there is GNU's `objdump` to ask. That of another CPU's Linux reads its own code alone.
const OBJDUMP: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));

/// What a disassembler makes of code: where each instruction starts, and its text.
fn disassembled(name: &str, code: Vec<u8>) -> Vec<(u32, String)> {
    extern crate std;
    use std::process::Command;

    let name = format!("rootstock-asm-{}-{name}", std::process::id());
    let file = std::env::temp_dir().join(name);
    std::fs::write(&file, code).unwrap();
    let output = Command::new("objdump")
        .args(["-D", "-b", "binary", "-m", "i386:x86-64"])
        .args(["-M", "intel", "--no-show-raw-insn"])
        .arg(&file)
        .output();
    std::fs::remove_file(&file).unwrap();
    let output = output.expect("objdump, of GNU binutils");
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines()
        .filter_map(|line| {
            let (at, text) = line.split_once(":\t")?;
            let at = u32::from_str_radix(at.trim(), 16).ok()?;
            let words: Vec<&str> = text.split_whitespace().collect();
            // Versions differ in what they call 16 bytes outside vector instructions.
            Some((at, words.join(" ").replace(" OWORD ", " XMMWORD ")))
        })
        .collect()
}

/// Each of [`crate::vop`]'s opcodes, with memory for its last operand, is the instruction of its name.
#[test]
fn a_disassembler_gives_every_opcode_its_name() {
    if !OBJDUMP {
        return;
    }
    let mut asm = Asm::new(SCRATCH, Vec::new(), &mut Buffers::default());
    let mut expected = Vec::new();
    for &(name, op) in [MAP_0F, MAP_0F38, MAP_0F3A, WIDE, EVEX]
        .into_iter()
        .flatten()
    {
        let memory = Vm::Mem(Mem::at(RSI, 0));
        // A shift's name ends with the extension, a store's says that it is one.
        let (plain, extension) = match name.rsplit_once('_') {
            Some((plain, "STORE")) => (plain, None),
            Some((plain, extension)) => (plain, extension.parse::<u8>().ok()),
            None => (name, None),
        };
        let plain = plain.to_lowercase();
        let immediate = op.map == 3
            || extension.is_some()
            || [
                "vcmp", "vshuf", "vpshufd", "vpshuflw", "vpshufhw", "vpinsrw",
            ]
            .iter()
            .any(|start| plain.starts_with(start));
        let to_general = plain.ends_with("2si");
        for high in [false, true] {
            // No general register is that high, and VEX has no shift of memory.
            if high && (op.evex.is_none() || to_general) {
                continue;
            }
            // Of AVX-512's, the one form there is.
            let evex = high || EVEX.iter().any(|(known, _)| *known == name);
            expected.push((asm.position(), evex, plain.clone()));
            let register = if high { 17 } else { 1 };
            let from_mask = plain.starts_with("vpmovm2");
            // These read no memory.
            let from_register = from_mask
                || ["vmovmsk", "vpmovmsk", "vsha512"]
                    .iter()
                    .any(|start| plain.starts_with(start));
            let memory = match plain.ends_with("2m") {
                _ if from_register => Vm::Reg(Xmm(1)),
                // A mask register is the destination, and a vector register the source.
                true => Vm::Reg(Xmm(register)),
                false => memory,
            };
            let register = if plain.ends_with("2m") { 1 } else { register };
            match extension {
                Some(extension) => {
                    let from = Vm::Reg(Xmm(register));
                    asm.vex(op, extension, 2, from, 1);
                }
                None => asm.vex(op, register, 0, memory, immediate.into()),
            }
            if immediate {
                // 0 and 1 have names of their own in some.
                asm.byte(2);
            }
        }
    }
    let read = disassembled("opcodes", asm.finish(&mut Buffers::default()));
    assert_eq!(read.len(), expected.len());
    for ((at, text), (meant_at, high, name)) in read.into_iter().zip(expected) {
        // Where there is a form for more registers too, it says which one this is.
        let mut read = text.trim_start_matches("{vex} ");
        read = read.split(' ').next().unwrap_or_default();
        if read.starts_with("vpclmul") {
            // Its immediate gives it other names too.
            read = "vpclmulqdq";
        }
        // EVEX names the elements where a mask could tell them apart.
        let evex = match name.as_str() {
            "vmovdqa" | "vmovdqu" => format!("{name}64"),
            "vpand" | "vpandn" | "vpor" | "vpxor" => format!("{name}d"),
            "vbroadcasti128" | "vinserti128" | "vextracti128" => name.replace("128", "32x4"),
            _ => name.replace("vround", "vrndscale"),
        };
        let mut name = if high { evex } else { name };
        if let Some(format) = name.strip_prefix("vcmp") {
            name = format!("vcmple{format}");
        } else if let Some(format) = name.strip_prefix("vpcmp").filter(|_| high)
            && EVEX.iter().any(|(known, _)| known.to_lowercase() == name)
        {
            name = format!("vpcmple{format}");
        }
        assert_eq!((at, read), (meant_at, name.as_str()), "{text}");
    }
}

/// 256 bits, the mask register, and the instructions of SHA.
#[test]
fn a_disassembler_reads_the_rarer_forms() {
    if !OBJDUMP {
        return;
    }
    let mut asm = Asm::new(SCRATCH, Vec::new(), &mut Buffers::default());
    let mut expected = Vec::new();
    let mut add = |asm: &mut Asm, emit: &dyn Fn(&mut Asm), text: String| {
        expected.push((asm.position(), text));
        emit(asm);
    };
    for (to, a) in [(0, 14), (15, 7), (17, 3), (2, 30), (31, 16)] {
        let (d, n, m) = (Xmm(to), Xmm(a), Xmm(to ^ a));
        let b = to ^ a;
        let text = format!("vpaddb ymm{to},ymm{a},ymm{b}");
        add(&mut asm, &|asm| asm.vector(VPADDB.wide(), d, n, m), text);
        for (compare, w, name) in [(VPCMPEQB, false, "eqb"), (VPCMPGTQ, true, "gtq")] {
            let text = format!("vpcmp{name} k1,xmm{a},xmm{b}");
            add(
                &mut asm,
                &|asm| asm.vector_mask(compare.into_mask(w), n, m),
                text,
            );
        }
        let text = format!("vpcmpnleuw k1,xmm{a},xmm{b}");
        add(&mut asm, &|asm| asm.vector_mask_imm(VPCMPUW, n, m, 6), text);
        let text = format!("vpmovm2d xmm{to},k1");
        add(&mut asm, &|asm| asm.vector_from_mask(VPMOVM2D, d), text);
        for (off, text) in [(Off::Stays, ""), (Off::Zero, "{z}")] {
            let text = format!("vpermi2b xmm{to}{{k1}}{text},xmm{a},xmm{b}");
            add(
                &mut asm,
                &|asm| asm.vector(VPERMI2B.masked(off), d, n, m),
                text,
            );
        }
        let text = format!("vpmovdw xmm{to},ymm{a}");
        add(
            &mut asm,
            &|asm| asm.vector_into(VPMOVDW.wide(), d, n, None),
            text,
        );
        if to | a < 16 {
            let text = format!("vextracti128 xmm{to},ymm{a},0x1");
            add(
                &mut asm,
                &|asm| asm.vector_into(VEXTRACTI128, d, n, Some(1)),
                text,
            );
            let text = format!("sha256msg1 xmm{to},xmm{a}");
            add(&mut asm, &|asm| asm.sha(0x38, 0xcc, d, n, None), text);
            let text = format!("sha1rnds4 xmm{to},xmm{a},0x2");
            add(&mut asm, &|asm| asm.sha(0x3a, 0xcc, d, n, Some(2)), text);
        }
    }
    assert_eq!(
        disassembled("rarer", asm.finish(&mut Buffers::default())),
        expected
    );
}

type Part = (&'static str, fn(&mut Listing));

const PARTS: [Part; 4] = [
    ("moves", moves),
    ("arithmetic", arithmetic),
    ("control", atomics_and_control),
    ("vectors", vectors),
];

/// For every register and every shape of an address.
#[test]
fn a_disassembler_reads_what_was_meant() {
    if !OBJDUMP {
        return;
    }
    for (part, emit) in PARTS {
        let mut listing = Listing {
            asm: Asm::new(SCRATCH, Vec::new(), &mut Buffers::default()),
            expected: Vec::new(),
        };
        emit(&mut listing);
        let mut read = disassembled(part, listing.asm.finish(&mut Buffers::default())).into_iter();
        for (at, meant) in &listing.expected {
            assert_eq!(read.next(), Some((*at, meant.clone())), "{part}");
        }
        assert_eq!(read.next(), None, "{part}");
        assert!(listing.expected.len() > 100, "{part}");
    }
}

/// These look like one operation, and are a program in the microcode of Intel's small cores, which does nothing else meanwhile. Each has
/// another way that is as quick on every other CPU. Read first at uops.info; the cycles for one, beside others of the same, and those of the
/// other way are our own measurement on a small core of an i9-13900H.
const PROGRAMS: [(&str, &str); 4] = [
    ("shrd", "14.2 cycles, and SHR, SHL and OR 1.1"),
    ("shld", "as SHRD"),
    ("vphaddd", "3.1 cycles, and two VSHUFPS and VPADDD 1.0"),
    ("vhaddps", "3.3 cycles, and two VSHUFPS and VADDPS 1.1"),
];

#[test]
fn no_emitter_has_what_is_a_program_in_a_small_core() {
    let mut names = Vec::new();
    for (_, emit) in PARTS {
        let mut listing = Listing {
            asm: Asm::new(SCRATCH, Vec::new(), &mut Buffers::default()),
            expected: Vec::new(),
        };
        emit(&mut listing);
        names.extend(listing.expected.into_iter().map(|(_, text)| text));
    }
    let tables = [MAP_0F, MAP_0F38, MAP_0F3A, WIDE, EVEX];
    names.extend(
        tables
            .into_iter()
            .flatten()
            .map(|(name, _)| name.to_lowercase()),
    );
    for (program, instead) in PROGRAMS {
        let found = names.iter().find(|name| name.starts_with(program));
        assert_eq!(found, None, "{instead}");
    }
}

/// What begins one ARM instruction, and says where it changed the ARM state.
fn commit(emit: impl FnOnce(&mut Asm)) -> Option<u32> {
    let mut asm = Asm::new(SCRATCH, Vec::new(), &mut Buffers::default());
    asm.pad(5);
    asm.begin();
    emit(&mut asm);
    asm.changed().map(|at| at - 5)
}

#[test]
fn scratch_registers_and_private_memory_are_no_change_of_the_arm_state() {
    let nothing = commit(|a| {
        for register in [RAX, RCX, RDX] {
            a.mov_imm(register, 1);
        }
        a.push(RSI);
        a.lea(Width::B64, RSP, Mem::at(RSP, 8));
        a.store(Width::B64, Mem::state(offset_of!(Cpu, scratch)), RAX);
        a.store(Width::B64, Mem::state(offset_of!(Cpu, scratch) + 56), RAX);
        a.alu(Width::B64, Alu::Cmp, RSI, R8);
        a.test(Width::B64, RSI, RSI);
        a.barrier();
        a.vector(
            Vop::new(1, 1, 0xd4, false, Some(true)),
            Xmm(13),
            Xmm(1),
            Xmm(2),
        );
    });
    assert_eq!(nothing, None);
}

#[test]
fn the_first_change_counts_and_is_behind_its_instruction() {
    // mov rcx, rsi; mov rsi, r8; mov r8, rcx: 3 bytes each.
    let exchange = commit(|a| {
        a.mov(Width::B64, RCX, RSI);
        a.mov(Width::B64, RSI, R8);
        a.mov(Width::B64, R8, RCX);
    });
    assert_eq!(exchange, Some(6));
    // An immediate belongs to its instruction.
    assert_eq!(
        commit(|a| a.alu_imm(Width::B32, Alu::Add, RSI, 0x1234)),
        Some(6)
    );
    let slot = Mem::state(offset_of!(Cpu, x));
    assert_eq!(commit(|a| a.store(Width::B64, slot, RAX)), Some(4));
    let guest = Mem::at(RSI, 0);
    assert_eq!(commit(|a| a.store(Width::B64, guest, RAX)), Some(3));
    assert_eq!(commit(|a| a.lock_xadd(Width::B64, guest, RAX)), Some(5));
    // Memory behind the scratch words is ARM state.
    let past = Mem::state(offset_of!(Cpu, scratch) + 64);
    assert!(commit(|a| a.store(Width::B64, past, RAX)).is_some());
    let rounds = offset_of!(Cpu, rounds);
    for (at, is_change) in [
        (rounds - 8, true),
        (rounds, false),
        (rounds + 136, false),
        (rounds + 144, true),
    ] {
        let changed = commit(|a| a.store(Width::B64, Mem::state(at), RAX));
        assert_eq!(changed.is_some(), is_change, "{at}");
    }
}

#[test]
fn what_overwrites_the_flags_is_known() {
    let lost = |emit: fn(&mut Asm)| {
        let mut asm = Asm::new(SCRATCH, Vec::new(), &mut Buffers::default());
        asm.begin();
        emit(&mut asm);
        asm.flags_lost().is_some()
    };
    assert!(lost(|a| a.alu(Width::B64, Alu::Add, RAX, RCX)));
    assert!(lost(|a| a.shift(Width::B64, Shift::Shl, RAX, 1)));
    assert!(!lost(|a| a.rorx(Width::B64, RAX, RCX, 1)));
    assert!(!lost(|a| a.shift_by(Width::B64, Shift::Shl, RAX, RCX, RDX)));
    assert!(!lost(|a| a.not(Width::B64, RAX)));
    assert!(!lost(|a| {
        a.lea(Width::B64, RAX, Mem::indexed(RCX, RDX, 0, 1));
    }));
    assert!(!lost(|a| a.mulx(RDX, RAX, RCX)));
    assert!(!lost(Asm::barrier));
    assert!(!lost(Asm::flags_to_ax));
}

#[test]
fn flags_from_ax_are_lost_at_the_addition_before_sahf() {
    let mut asm = Asm::new(SCRATCH, Vec::new(), &mut Buffers::default());
    asm.begin();
    asm.ax_to_flags();
    // `add al, 0x7f` has two bytes.
    assert_eq!((asm.flags_lost(), asm.position()), (Some(2), 3));
}

#[test]
fn an_exits_displacement_is_aligned_wherever_it_starts() {
    for before in 0..8 {
        let mut asm = Asm::new(SCRATCH, Vec::new(), &mut Buffers::default());
        asm.pad(before);
        for near in [asm.exit(), asm.exit_if(Cc::Ne)] {
            assert_eq!(Asm::displacement(near) % 4, 0);
        }
    }
}

#[test]
fn a_jump_ends_in_the_quarter_of_16_bytes_that_it_is_to_end_in() {
    for (before, quarter) in (0..16).flat_map(|before| (0..4).map(move |quarter| (before, quarter)))
    {
        let mut asm = Asm::new(SCRATCH, Vec::new(), &mut Buffers::default());
        asm.pad(before);
        let _: Near = asm.jump_in(quarter);
        let last = asm.position() as usize - 1;
        assert_eq!(last / 4 % 4, usize::from(quarter));
        assert!(last - before <= 12 + 4);
    }
}

#[test]
fn a_short_loop_lies_in_one_cache_line_wherever_it_begins() {
    const LINE: u32 = 64;
    for (before, bytes) in (0..64).flat_map(|before| (0..=60).map(move |bytes| (before, bytes))) {
        for shortens in [false, true] {
            let mut buffers = Buffers::default();
            let mut asm = Asm::new(SCRATCH, Vec::new(), &mut buffers);
            if shortens {
                asm.shorten_jumps();
            }
            asm.pad(before);
            let jump = if shortens { 2 } else { 6 };
            let loop_bytes = bytes as u32 + jump;
            asm.head(loop_bytes);
            let mut head = asm.position();
            asm.pad(bytes);
            let back = asm.jump_if(Cc::Ne);
            asm.aim(back, head);
            let _: Vec<u8> = asm.finish(&mut buffers);
            head = buffers.moves.to(head);
            let moved = head - before as u32;
            let place = |at: u32| (at + BEGINS_AT) % LINE;
            let fits = |start: u32| place(start) + loop_bytes <= LINE;
            let is_short = loop_bytes <= SHORT_LOOP;
            assert!(!is_short || fits(head), "{bytes} bytes behind {before}");
            // None that is long or fits is moved.
            assert_eq!(moved != 0, is_short && !fits(before as u32));
            assert!(moved == 0 || place(head) == 0);
        }
    }
}

#[test]
fn a_rewind_forgets_all_since_the_mark() {
    let mut asm = Asm::new(SCRATCH, Vec::new(), &mut Buffers::default());
    asm.mov_imm(RSI, 1);
    let mark = asm.begin();
    asm.alu(Width::B64, Alu::Add, RSI, RAX);
    asm.rewind(mark);
    assert_eq!(asm.position(), mark.code as u32);
    assert_eq!((asm.changed(), asm.flags_lost()), (None, None));
}

#[test]
fn a_constant_is_read_from_behind_the_code() {
    const PALIGNR: Vop = Vop::new(1, 3, 0x0f, false, Some(false));
    let mut asm = Asm::new(SCRATCH, Vec::new(), &mut Buffers::default());
    let first = asm.constant(1);
    let second = asm.constant(2);
    assert_eq!(asm.constant(1), first);
    asm.vector_imm(PALIGNR, Xmm(0), Xmm(0), second, 7);
    let end = asm.position() as usize;
    let code = asm.finish(&mut Buffers::default());
    let distance = u32::from_le_bytes(code[end - 5..end - 1].try_into().unwrap());
    let at = end + distance as usize;
    assert_eq!(at % 16, 0);
    assert_eq!(code[at..at + 16], 2u128.to_le_bytes());
    assert_eq!(code.len(), at + 16);
}

fn shortening(buffers: &mut Buffers) -> Asm {
    let mut asm = Asm::new(SCRATCH, Vec::new(), buffers);
    asm.shorten_jumps();
    asm
}

/// One jump over so many bytes of NOPs, or back over them, and its code.
fn jump_over(bytes: usize, on: Option<Cc>, back: bool) -> Vec<u8> {
    let mut asm = shortening(&mut Buffers::default());
    let jump = |asm: &mut Asm| match on {
        Some(on) => asm.jump_if(on),
        None => asm.jump(),
    };
    if back {
        asm.pad(bytes);
        let from = jump(&mut asm);
        asm.aim(from, 0);
    } else {
        let from = jump(&mut asm);
        asm.pad(bytes);
        let to = asm.position();
        asm.aim(from, to);
    }
    asm.finish(&mut Buffers::default())
}

#[test]
fn a_jump_is_short_as_far_as_one_byte_reaches() {
    for (on, short, long) in [(None, 0xeb, 5), (Some(Cc::E), 0x74, 6)] {
        for bytes in [1, 127] {
            let code = jump_over(bytes, on, false);
            assert_eq!(
                (&code[..2], code.len()),
                (&[short, bytes as u8][..], 2 + bytes)
            );
        }
        assert_eq!(jump_over(128, on, false).len(), long + 128);
        let code = jump_over(126, on, true);
        assert_eq!((&code[126..], code.len()), (&[short, 0x80][..], 128));
        assert_eq!(jump_over(127, on, true).len(), long + 127);
    }
}

#[test]
fn a_jump_that_a_relocation_aims_keeps_its_four_bytes() {
    assert_eq!(jump_over(0, None, false), [0xe9, 0, 0, 0, 0]);
}

#[test]
fn a_unit_whose_short_jumps_may_reach_no_further_stays_as_it_is() {
    let mut asm = shortening(&mut Buffers::default());
    let first = asm.jump();
    asm.pad(4);
    let target = asm.position();
    asm.aim(first, target);
    let over = asm.skip();
    let start = asm.position();
    // They have no prefixes now, and may need some once the first jump is short.
    for _ in 0..15 {
        let _: Near = asm.exit();
        asm.pad(3);
    }
    let end = asm.position();
    assert!(end - start > 127 - 15 * 3);
    asm.land(over);
    let mut buffers = Buffers::default();
    let code = asm.finish(&mut buffers);
    assert!(!buffers.moves.any());
    assert_eq!(code.len(), end as usize);
}

#[test]
fn a_unit_of_too_many_jumps_is_right_as_it_is() {
    let mut asm = shortening(&mut Buffers::default());
    for _ in 0..MOST + 1 {
        let jump = asm.jump();
        asm.aim(jump, 0);
    }
    let code = asm.finish(&mut Buffers::default());
    assert_eq!(code.len(), 5 * (MOST + 1));
    let last = i32::from_le_bytes(*code.last_chunk().unwrap());
    assert_eq!(last, -(code.len() as i32));
}

/// Something in the code whose place matters.
enum Placed {
    /// The start of a jump or call to a label.
    To { at: u32, label: usize },
    /// The displacement of an exit.
    Exit { at: u32 },
    /// The start of a jump back to the head of a loop.
    Back { at: u32, head: u32 },
    /// The start of a jump that is to end in this quarter of 16 bytes.
    In { at: u32, quarter: u8 },
}

/// Programs of jumps of all kinds, exits and labels: behind the pass everything goes where it went before, and exits are
/// aligned. A label is a NOP of four bytes with the label's number in it.
#[test]
fn what_moves_together_still_leads_to_the_same_places() {
    let mut random = Random(1);
    let mut buffers = Buffers::default();
    let (mut shorts, mut moved) = (0, 0);
    for _ in 0..3000 {
        let mut asm = shortening(&mut buffers);
        let labels = 1 + random.below(12) as usize;
        let mut places = Vec::new();
        let (mut placed, mut aims, mut skip) = (Vec::new(), Vec::new(), None::<(Short, u32)>);
        let constant = asm.constant(7);
        let mut constants = Vec::new();
        while places.len() < labels {
            for _ in 0..random.below(12) {
                let at = asm.position();
                let label = random.below(labels as u64) as usize;
                match random.below(11) {
                    8 => {
                        asm.head(20);
                        // Some have a loop behind them.
                        if random.below(2) == 0 {
                            let head = asm.position();
                            asm.pad(random.below(30) as usize);
                            let at = asm.position();
                            let back = asm.jump_if(Cc::Ne);
                            asm.aim(back, head);
                            placed.push(Placed::Back { at, head });
                        }
                    }
                    0 | 1 => aims.push((asm.jump_if(Cc::L), label, at)),
                    2 => aims.push((asm.jump(), label, at)),
                    3 => aims.push((asm.call(), label, at)),
                    4 => {
                        let near = if random.below(2) == 0 {
                            asm.exit()
                        } else {
                            asm.exit_if(Cc::G)
                        };
                        let at = Asm::displacement(near);
                        placed.push(Placed::Exit { at });
                    }
                    5 => {
                        asm.vector(LOAD, Xmm(1), Xmm(0), constant);
                        constants.push(asm.position());
                    }
                    7 => {
                        let quarter = random.below(4) as u8;
                        let near = asm.jump_in(quarter);
                        let at = near.0 as u32 - 5;
                        placed.push(Placed::In { at, quarter });
                        aims.push((near, label, at));
                    }
                    6 if skip.is_none() => skip = Some((asm.skip_if(Cc::O), at)),
                    _ => asm.pad(random.below(30) as usize),
                }
            }
            if let Some((from, at)) = skip.take() {
                // It ends at the label.
                if asm.position() - at < 120 {
                    asm.land(from);
                    placed.push(Placed::To {
                        at,
                        label: places.len(),
                    });
                }
            }
            let number = places.len() as u8;
            places.push(asm.position());
            asm.bytes(&[0x0f, 0x1f, 0x40, number]);
        }
        for (from, label, at) in aims {
            asm.aim(from, places[label]);
            placed.push(Placed::To { at, label });
        }
        let before = asm.position() as usize;
        let code = asm.finish(&mut buffers);
        let moves = &mut buffers.moves;
        moved += usize::from(moves.any());
        let here = |place: u32| code[place as usize..].iter().copied();
        for (number, &place) in places.iter().enumerate() {
            let meant = [0x0f, 0x1f, 0x40, number as u8];
            assert!(here(moves.to(place)).take(4).eq(meant), "label {number}");
        }
        for one in placed {
            match one {
                Placed::To { at, label } => {
                    let at = moves.to(at) as usize;
                    let near = |from: usize| {
                        let bytes = code[from..from + 4].try_into().unwrap();
                        (from + 4) as i64 + i64::from(i32::from_le_bytes(bytes))
                    };
                    let target = match code[at] {
                        0x70..=0x7f | 0xeb => {
                            shorts += 1;
                            (at + 2) as i64 + i64::from(code[at + 1] as i8)
                        }
                        0x0f => near(at + 2),
                        0xe8 | 0xe9 => near(at + 1),
                        other => panic!("{other:#x} is no jump"),
                    };
                    assert_eq!(target, i64::from(moves.to(places[label])));
                }
                Placed::Back { at, head } => {
                    let [at, head] = [at, head].map(|place| moves.to(place));
                    let end = at + 2;
                    assert_eq!(code[at as usize], 0x75);
                    let target = end.wrapping_add_signed((code[at as usize + 1] as i8).into());
                    assert_eq!(target, head);
                    let [first, last] = [head, end - 1].map(|at| (at + BEGINS_AT) / 64);
                    assert!(end - head > SHORT_LOOP || first == last, "{head} to {end}");
                }
                Placed::Exit { at } => {
                    let at = moves.to(at);
                    assert_eq!(at % 4, 0);
                    assert!(matches!(code[at as usize - 1], 0xe9 | 0x8f));
                }
                Placed::In { at, quarter } => {
                    let at = moves.to(at) as usize;
                    let last = at + if code[at] == 0xeb { 1 } else { 4 };
                    assert_eq!(last / 4 % 4, usize::from(quarter));
                }
            }
        }
        for end in constants {
            let end = moves.to(end) as usize;
            let distance = u32::from_le_bytes(code[end - 4..end].try_into().unwrap());
            let at = end + distance as usize;
            assert_eq!((at % 16, &code[at..at + 16]), (0, &7u128.to_le_bytes()[..]));
        }
        assert!(code.len() <= before.next_multiple_of(16) + 16);
    }
    assert!(shorts > 10_000 && moved > 2000, "{shorts} {moved}");
}
