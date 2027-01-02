//! A translator of a few instructions, for the tests of this crate that need to know what the units
//! are: which words make one, and which stub they call.

use runtime::{Access, Hints, Host, Peek, Reach, Translate, Undone};
use state::{Cpu, Flags, Plan, Vcpu};
use unit::{CALL, Ctx, EntryPoint, Exit, FlagsAt, Home, JMP, MapId, Reloc, Row, Stub, Unit};

/// Knows ADD of an immediate, LDR and STR of an X register without an offset, B, SVC, HVC and BRK; LDRH,
/// by `Stub::Mem`; and SUBS of 0, by `Stub::Op`. All else is undefined, and so are registers that the
/// plan leaves in memory. A branch ends its unit.
pub(crate) struct Small(pub(crate) Plan);

/// The host code of an instruction.
#[derive(Default)]
struct Piece {
    before: Vec<u8>,
    stub: Option<Stub>,
    /// The unit ends here, and goes on at the word this far from it.
    to: Option<i32>,
}

/// The numbers of the rare instructions.
const SUBS: u16 = 1;
const LDRH: u16 = 2;

const LDR_WORD: u32 = 0x3e5;
const STR_WORD: u32 = 0x3e4;

const NOP: u8 = 0x90;

/// `opcode` with `register` and what `base` points at.
fn operation(opcode: u8, register: u8, base: u8) -> Vec<u8> {
    let rex = 0x48 | register >> 3 << 2 | base >> 3;
    vec![rex, opcode, 0x40 | (register & 7) << 3 | base & 7, 0]
}

impl Small {
    fn home(&self, register: u32) -> Option<u8> {
        match self.0.map.x[(register & 31) as usize] {
            // The others need more than ModRM.
            Home::Reg(home) if home & 7 != 4 => Some(home),
            _ => None,
        }
    }

    /// `None`: undefined.
    fn piece(&self, word: u32) -> Option<Piece> {
        let then = |stub, to| {
            Some(Piece {
                stub: Some(stub),
                to,
                ..Piece::default()
            })
        };
        let before = |before| {
            Some(Piece {
                before,
                ..Piece::default()
            })
        };
        match word >> 22 {
            0x244 => {
                let (d, n) = (self.home(word)?, self.home(word >> 5)?);
                // mov eax, immediate; lea d, [n + rax]
                let mut code = vec![0xb8];
                code.extend((word >> 10 & 0xfff).to_le_bytes());
                let rex = 0x48 | d >> 3 << 2 | n >> 3;
                code.extend([rex, 0x8d, 0x44 | (d & 7) << 3, n & 7, 0]);
                return before(code);
            }
            LDR_WORD | STR_WORD => {
                let opcode = if word >> 22 == LDR_WORD { 0x8b } else { 0x89 };
                let (t, n) = (self.home(word)?, self.home(word >> 5)?);
                return before(operation(opcode, t, n));
            }
            0x1e5 => return then(Stub::Mem(LDRH), None),
            0x3c4 => return then(Stub::Op(SUBS), None),
            _ => {}
        }
        if word >> 26 == 5 {
            return Some(Piece {
                to: Some((word << 6).cast_signed() >> 6),
                ..Piece::default()
            });
        }
        match word & 0xffe0_001f {
            0xd400_0001 => then(Stub::Svc, Some(1)),
            0xd400_0002 => then(Stub::Hvc, Some(1)),
            0xd420_0000 => then(Stub::Brk, Some(1)),
            _ => None,
        }
    }
}

impl Translate for Small {
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        _: Ctx,
        _: &Hints<'_>,
        _: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool {
        out.entries.push(EntryPoint {
            word: entry,
            host: 0,
        });
        let mut at = entry;
        let mut to = None;
        while to.is_none()
            && let Some(&word) = words.get(at as usize)
        {
            let piece = self.piece(word).unwrap_or(Piece {
                stub: Some(Stub::Undefined),
                to: Some(1),
                ..Piece::default()
            });
            // What has a stub, or no code at all, can still be started again at the byte behind.
            let calls = piece.stub.is_some() || piece.before.is_empty();
            out.side.push(Row {
                host: out.code.len() as u32,
                word: at,
                len: 1,
                flags: FlagsAt::Saved,
                map: MapId::PLAN,
                commit: piece.before.len() as u16 + u16::from(calls),
                enter: true,
            });
            out.code.extend(piece.before);
            if let Some(id) = piece.stub {
                if !id.is_called() {
                    out.code.extend([CALL, 0, 0, 0, 0, JMP]);
                } else {
                    out.code.push(CALL);
                }
                out.relocs.push(Reloc::Stub {
                    at: out.code.len() as u32,
                    id,
                });
                out.code.extend([0; 4]);
            }
            // No row is empty.
            out.code.push(NOP);
            to = piece.to.map(|to| at as i32 + to);
            at += 1;
        }
        while out.code.len() % 4 != 3 {
            out.code.push(NOP);
        }
        out.exits.push(Exit {
            host: out.code.len() as u32,
            target: i64::from(to.unwrap_or(at as i32)) * 4,
        });
        out.code.extend([JMP, 0, 0, 0, 0]);
        out.used.push(entry..at);
        true
    }

    fn operate(&mut self, _: u16, cpu: &mut Cpu, word: u32) {
        let value = cpu.x[(word >> 5 & 31) as usize];
        cpu.x[(word & 31) as usize] = value;
        let sign = u32::from(value >> 63 != 0);
        let zero = u32::from(value == 0);
        cpu.flags = Flags::from_arm(sign << 31 | zero << 30 | 1 << 29);
    }

    fn access(
        &mut self,
        _: u16,
        vcpu: &mut Vcpu,
        word: u32,
        host: &mut dyn Host,
    ) -> Result<(), Undone> {
        let mut value = [0; 2];
        let va = vcpu.cpu.x[(word >> 5 & 31) as usize];
        let fault = |va| Undone::Fault(Access { va, write: false });
        host.read(vcpu, va, &mut value).map_err(fault)?;
        vcpu.cpu.x[(word & 31) as usize] = u16::from_le_bytes(value).into();
        Ok(())
    }

    fn reach(&mut self, vcpu: &Vcpu, word: u32) -> Option<Reach> {
        let load = word >> 22 == LDR_WORD;
        let n = (word >> 5 & 31) as usize;
        (load || word >> 22 == STR_WORD).then(|| Reach {
            va: vcpu.cpu.x.get(n).copied().unwrap_or(vcpu.cpu.sp),
            bytes: 8,
            read: load,
            write: !load,
            user: false,
        })
    }
}
