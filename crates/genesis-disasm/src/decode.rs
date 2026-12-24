use super::fmt::{addr_hex, cc_name, reg_list, signed_hex};

/// Longest 68000 instruction in bytes. Pass at least this many bytes to
/// [`disassemble`] to be sure an instruction is not cut short.
pub const MAX_INSTR_BYTES: usize = 10;

/// Result of disassembling one instruction
#[derive(Debug, Clone)]
pub struct DisasmResult {
    /// Address this instruction was at
    pub addr: u32,
    /// Number of bytes consumed (2, 4, 6, 8 or 10)
    pub size: usize,
    /// Human-readable mnemonic + operands
    pub text: String,
    /// Raw bytes for the instruction
    pub bytes: Vec<u8>,
    /// Destination of a branch, jump or call, when it is known statically
    /// (Bcc, BRA, BSR, DBcc, and JMP/JSR to an absolute or `(d16, PC)`
    /// address). Always a 24-bit address.
    pub target: Option<u32>,
}

/// Disassemble one M68000 instruction from `data` at offset 0,
/// treating it as if it's at `base_addr` in the address space.
///
/// Illegal opcodes, and instructions that run past the end of `data`, are
/// shown as a two-byte `DC.W`.
pub fn disassemble(data: &[u8], base_addr: u32) -> DisasmResult {
    if data.len() < 2 {
        return DisasmResult {
            addr: base_addr,
            size: 2,
            text: "???".into(),
            bytes: data.to_vec(),
            target: None,
        };
    }

    let op = u16::from_be_bytes([data[0], data[1]]);
    let mut d = Decoder { data, base: base_addr, pos: 2, target: None };
    let (text, size, target) = match d.decode(op) {
        Some(text) => (text, d.pos, d.target),
        None => (format!("DC.W ${op:04X}"), 2, None),
    };

    DisasmResult { addr: base_addr, size, text, bytes: data[..size].to_vec(), target }
}

/// Disassemble a slice of bytes into multiple instructions
pub fn disassemble_range(data: &[u8], base_addr: u32, max_instrs: usize) -> Vec<DisasmResult> {
    let mut results = Vec::new();
    let mut offset = 0usize;
    while offset + 1 < data.len() && results.len() < max_instrs {
        let r = disassemble(&data[offset..], base_addr.wrapping_add(offset as u32));
        offset += r.size;
        results.push(r);
    }
    results
}

// ── Effective address classes ────────────────────────────────────────────────
// One bit per addressing mode: modes 0-6 use bits 0-6, mode 7 uses 7 + register.

const DN: u16 = 1 << 0;
const AN: u16 = 1 << 1;
const IND: u16 = 1 << 2;
const POSTINC: u16 = 1 << 3;
const PREDEC: u16 = 1 << 4;
const PC_REL: u16 = 1 << 9 | 1 << 10;
const IMM: u16 = 1 << 11;

const CTRL_ALT: u16 = IND | 1 << 5 | 1 << 6 | 1 << 7 | 1 << 8;
const CTRL: u16 = CTRL_ALT | PC_REL;
const MEM_ALT: u16 = CTRL_ALT | POSTINC | PREDEC;
const DATA_ALT: u16 = MEM_ALT | DN;
const DATA: u16 = DATA_ALT | PC_REL | IMM;
const ALL: u16 = DATA | AN;

#[derive(Clone, Copy, PartialEq)]
enum Size { B, W, L }

impl Size {
    /// The usual two-bit size field; 3 is not a size.
    fn from_bits(bits: u16) -> Option<Size> {
        match bits & 3 {
            0 => Some(Size::B),
            1 => Some(Size::W),
            2 => Some(Size::L),
            _ => None,
        }
    }

    fn name(self) -> char {
        match self { Size::B => 'B', Size::W => 'W', Size::L => 'L' }
    }

    /// `modes`, without An for byte operations.
    fn restrict(self, modes: u16) -> u16 {
        if self == Size::B { modes & !AN } else { modes }
    }
}

struct Decoder<'a> {
    data: &'a [u8],
    base: u32,
    /// Offset of the next extension word
    pos: usize,
    target: Option<u32>,
}

/// Every method returns `None` if the instruction is illegal or cut short.
impl Decoder<'_> {
    fn word(&mut self) -> Option<u16> {
        let b = self.data.get(self.pos..self.pos + 2)?;
        self.pos += 2;
        Some(u16::from_be_bytes([b[0], b[1]]))
    }

    fn long(&mut self) -> Option<u32> {
        Some((self.word()? as u32) << 16 | self.word()? as u32)
    }

    /// Address of the next extension word: the base of PC-relative operands.
    fn here(&self) -> u32 {
        self.base.wrapping_add(self.pos as u32)
    }

    fn immediate(&mut self, size: Size) -> Option<String> {
        Some(match size {
            Size::B => format!("#${:02X}", self.word()? & 0xFF),
            Size::W => format!("#${:04X}", self.word()?),
            Size::L => format!("#${:08X}", self.long()?),
        })
    }

    /// Displacement and index register of a brief extension word.
    fn index(&mut self) -> Option<(i32, String)> {
        let w = self.word()?;
        let bank = if w & 0x8000 != 0 { 'A' } else { 'D' };
        let size = if w & 0x0800 != 0 { 'l' } else { 'w' };
        Some((w as i8 as i32, format!("{bank}{}.{size}", (w >> 12) & 7)))
    }

    /// Operand for the low six bits of `op`, if its mode is in `allowed`.
    fn ea(&mut self, op: u16, size: Size, allowed: u16) -> Option<String> {
        self.ea_target(op, size, allowed).map(|(text, _)| text)
    }

    /// Like `ea`, also returning the address if it is statically known.
    fn ea_target(&mut self, op: u16, size: Size, allowed: u16) -> Option<(String, Option<u32>)> {
        let (mode, reg) = ((op >> 3) & 7, op & 7);
        let kind = if mode == 7 { 7 + reg } else { mode };
        if allowed & (1 << kind) == 0 {
            return None;
        }
        let mut target = None;
        let text = match kind {
            0 => format!("D{reg}"),
            1 => format!("A{reg}"),
            2 => format!("(A{reg})"),
            3 => format!("(A{reg})+"),
            4 => format!("-(A{reg})"),
            5 => format!("({}, A{reg})", signed_hex(self.word()? as i16 as i32)),
            6 => {
                let (disp, xn) = self.index()?;
                format!("({}, A{reg}, {xn})", signed_hex(disp))
            }
            7 => {
                let addr = self.word()? as i16 as i32;
                target = Some(addr as u32);
                format!("(${addr:04X}).w")
            }
            8 => {
                let addr = self.long()?;
                target = Some(addr);
                format!("(${addr:08X}).l")
            }
            9 => {
                let base = self.here();
                let addr = base.wrapping_add(self.word()? as i16 as u32);
                target = Some(addr);
                format!("({}, PC)", addr_hex(addr))
            }
            10 => {
                let base = self.here();
                let (disp, xn) = self.index()?;
                format!("({}, PC, {xn})", addr_hex(base.wrapping_add(disp as u32)))
            }
            11 => self.immediate(size)?,
            _ => return None,
        };
        Some((text, target))
    }

    fn branch_to(&mut self, addr: u32) -> String {
        self.target = Some(addr & 0x00FF_FFFF);
        addr_hex(addr)
    }

    fn decode(&mut self, op: u16) -> Option<String> {
        let rx = (op >> 9) & 7;
        match op >> 12 {
            0x0 => self.group_0(op),
            0x1..=0x3 => self.move_(op),
            0x4 => self.group_4(op),
            0x5 => self.group_5(op),
            0x6 => {
                let base = self.here();
                let disp = match op as u8 {
                    0 => self.word()? as i16 as i32,
                    d => d as i8 as i32,
                };
                let dest = self.branch_to(base.wrapping_add(disp as u32));
                let cc = match (op >> 8) & 15 { 0 => "RA", 1 => "SR", cc => cc_name(cc) };
                Some(format!("B{cc} {dest}"))
            }
            0x7 if op & 0x0100 == 0 => {
                Some(format!("MOVEQ #{}, D{rx}", signed_hex(op as i8 as i32)))
            }
            0x8 => match (op >> 6) & 7 {
                3 => Some(format!("DIVU {}, D{rx}", self.ea(op, Size::W, DATA)?)),
                7 => Some(format!("DIVS {}, D{rx}", self.ea(op, Size::W, DATA)?)),
                4 if op & 0x30 == 0 => Some(format!("SBCD {}", reg_or_predec(op))),
                _ => self.alu("OR", op, DATA, MEM_ALT),
            },
            0x9 => self.add_sub("SUB", op),
            0xB => match (op >> 6) & 7 {
                3 => Some(format!("CMPA.W {}, A{rx}", self.ea(op, Size::W, ALL)?)),
                7 => Some(format!("CMPA.L {}, A{rx}", self.ea(op, Size::L, ALL)?)),
                4..=6 if op & 0x38 == 0x08 => {
                    let size = Size::from_bits(op >> 6)?.name();
                    Some(format!("CMPM.{size} (A{})+, (A{rx})+", op & 7))
                }
                4..=6 => self.alu("EOR", op, 0, DATA_ALT),
                _ => self.alu("CMP", op, ALL, 0),
            },
            0xC => match (op >> 6) & 7 {
                3 => Some(format!("MULU {}, D{rx}", self.ea(op, Size::W, DATA)?)),
                7 => Some(format!("MULS {}, D{rx}", self.ea(op, Size::W, DATA)?)),
                4 if op & 0x30 == 0 => Some(format!("ABCD {}", reg_or_predec(op))),
                5 if op & 0x38 == 0x00 => Some(format!("EXG D{rx}, D{}", op & 7)),
                5 if op & 0x38 == 0x08 => Some(format!("EXG A{rx}, A{}", op & 7)),
                6 if op & 0x38 == 0x08 => Some(format!("EXG D{rx}, A{}", op & 7)),
                _ => self.alu("AND", op, DATA, MEM_ALT),
            },
            0xD => self.add_sub("ADD", op),
            0xE => self.shift(op),
            // 0xA and 0xF trap to the line-A and line-F emulator vectors.
            _ => None,
        }
    }

    /// `<ea>, Dn` or `Dn, <ea>` arithmetic, with the modes legal in each form.
    fn alu(&mut self, name: &str, op: u16, src: u16, dst: u16) -> Option<String> {
        let size = Size::from_bits(op >> 6)?;
        let (dn, s) = ((op >> 9) & 7, size.name());
        Some(if op & 0x0100 != 0 {
            format!("{name}.{s} D{dn}, {}", self.ea(op, size, dst)?)
        } else {
            format!("{name}.{s} {}, D{dn}", self.ea(op, size, size.restrict(src))?)
        })
    }

    fn add_sub(&mut self, name: &str, op: u16) -> Option<String> {
        let rx = (op >> 9) & 7;
        match (op >> 6) & 7 {
            3 => Some(format!("{name}A.W {}, A{rx}", self.ea(op, Size::W, ALL)?)),
            7 => Some(format!("{name}A.L {}, A{rx}", self.ea(op, Size::L, ALL)?)),
            4..=6 if op & 0x30 == 0 => {
                let size = Size::from_bits(op >> 6)?.name();
                Some(format!("{name}X.{size} {}", reg_or_predec(op)))
            }
            _ => self.alu(name, op, ALL, MEM_ALT),
        }
    }

    /// Immediate arithmetic, bit operations and MOVEP
    fn group_0(&mut self, op: u16) -> Option<String> {
        const BIT_OPS: [&str; 4] = ["BTST", "BCHG", "BCLR", "BSET"];
        let bit_op = (op >> 6) & 3;
        let rx = (op >> 9) & 7;

        if op & 0x0100 != 0 {
            if op & 0x38 == 0x08 {
                let size = if op & 0x40 != 0 { 'L' } else { 'W' };
                let mem = format!("({}, A{})", signed_hex(self.word()? as i16 as i32), op & 7);
                return Some(if op & 0x80 != 0 {
                    format!("MOVEP.{size} D{rx}, {mem}")
                } else {
                    format!("MOVEP.{size} {mem}, D{rx}")
                });
            }
            let modes = if bit_op == 0 { DATA } else { DATA_ALT };
            let ea = self.ea(op, Size::B, modes)?;
            return Some(format!("{} D{rx}, {ea}", BIT_OPS[bit_op as usize]));
        }

        if rx == 4 {
            let bit = self.word()? & 0xFF;
            let modes = if bit_op == 0 { DATA & !IMM } else { DATA_ALT };
            let ea = self.ea(op, Size::B, modes)?;
            return Some(format!("{} #${bit:X}, {ea}", BIT_OPS[bit_op as usize]));
        }

        let name = match rx {
            0 => "ORI", 1 => "ANDI", 2 => "SUBI", 3 => "ADDI", 5 => "EORI", 6 => "CMPI",
            _ => return None,
        };
        if matches!(rx, 0 | 1 | 5) {
            match op & 0xFF {
                0x3C => return Some(format!("{name} {}, CCR", self.immediate(Size::B)?)),
                0x7C => return Some(format!("{name} {}, SR", self.immediate(Size::W)?)),
                _ => {}
            }
        }
        let size = Size::from_bits(op >> 6)?;
        let imm = self.immediate(size)?;
        Some(format!("{name}.{} {imm}, {}", size.name(), self.ea(op, size, DATA_ALT)?))
    }

    fn move_(&mut self, op: u16) -> Option<String> {
        let size = match op >> 12 { 1 => Size::B, 2 => Size::L, _ => Size::W };
        // The destination field has register and mode swapped.
        let (dst_reg, dst_mode) = ((op >> 9) & 7, (op >> 6) & 7);
        let src = self.ea(op, size, size.restrict(ALL))?;
        let dst = self.ea(dst_mode << 3 | dst_reg, size, size.restrict(DATA_ALT | AN))?;
        let name = if dst_mode == 1 { "MOVEA" } else { "MOVE" };
        Some(format!("{name}.{} {src}, {dst}", size.name()))
    }

    fn group_4(&mut self, op: u16) -> Option<String> {
        let reg = op & 7;
        let an = (op >> 9) & 7;

        match op {
            0x4AFC => return Some("ILLEGAL".into()),
            0x4E70 => return Some("RESET".into()),
            0x4E71 => return Some("NOP".into()),
            0x4E72 => return Some(format!("STOP {}", self.immediate(Size::W)?)),
            0x4E73 => return Some("RTE".into()),
            0x4E75 => return Some("RTS".into()),
            0x4E76 => return Some("TRAPV".into()),
            0x4E77 => return Some("RTR".into()),
            _ => {}
        }
        match op & 0xFFF8 {
            0x4840 => return Some(format!("SWAP D{reg}")),
            0x4880 => return Some(format!("EXT.W D{reg}")),
            0x48C0 => return Some(format!("EXT.L D{reg}")),
            0x4E40 | 0x4E48 => return Some(format!("TRAP #${:X}", op & 15)),
            0x4E50 => {
                let disp = self.word()? as i16 as i32;
                return Some(format!("LINK A{reg}, #{}", signed_hex(disp)));
            }
            0x4E58 => return Some(format!("UNLK A{reg}")),
            0x4E60 => return Some(format!("MOVE A{reg}, USP")),
            0x4E68 => return Some(format!("MOVE USP, A{reg}")),
            _ => {}
        }
        match op & 0xF1C0 {
            0x4180 => return Some(format!("CHK {}, D{an}", self.ea(op, Size::W, DATA)?)),
            0x41C0 => return Some(format!("LEA {}, A{an}", self.ea(op, Size::L, CTRL)?)),
            _ => {}
        }
        match op & 0xFFC0 {
            0x40C0 => return Some(format!("MOVE SR, {}", self.ea(op, Size::W, DATA_ALT)?)),
            0x44C0 => return Some(format!("MOVE {}, CCR", self.ea(op, Size::W, DATA)?)),
            0x46C0 => return Some(format!("MOVE {}, SR", self.ea(op, Size::W, DATA)?)),
            0x4800 => return Some(format!("NBCD {}", self.ea(op, Size::B, DATA_ALT)?)),
            0x4840 => return Some(format!("PEA {}", self.ea(op, Size::L, CTRL)?)),
            0x4AC0 => return Some(format!("TAS {}", self.ea(op, Size::B, DATA_ALT)?)),
            0x4880 | 0x48C0 | 0x4C80 | 0x4CC0 => {
                let size = if op & 0x40 != 0 { Size::L } else { Size::W };
                let mask = self.word()?;
                return Some(if op & 0x0400 != 0 {
                    let ea = self.ea(op, size, CTRL | POSTINC)?;
                    format!("MOVEM.{} {ea}, {}", size.name(), reg_list(mask))
                } else {
                    let ea = self.ea(op, size, CTRL_ALT | PREDEC)?;
                    let predec = op & 0x38 == 0x20;
                    let mask = if predec { mask.reverse_bits() } else { mask };
                    format!("MOVEM.{} {}, {ea}", size.name(), reg_list(mask))
                });
            }
            0x4E80 | 0x4EC0 => {
                let (ea, target) = self.ea_target(op, Size::L, CTRL)?;
                self.target = target.map(|t| t & 0x00FF_FFFF);
                let name = if op & 0x40 != 0 { "JMP" } else { "JSR" };
                return Some(format!("{name} {ea}"));
            }
            _ => {}
        }
        let name = match op & 0xFF00 {
            0x4000 => "NEGX", 0x4200 => "CLR", 0x4400 => "NEG", 0x4600 => "NOT", 0x4A00 => "TST",
            _ => return None,
        };
        let size = Size::from_bits(op >> 6)?;
        Some(format!("{name}.{} {}", size.name(), self.ea(op, size, DATA_ALT)?))
    }

    /// ADDQ, SUBQ, Scc and DBcc
    fn group_5(&mut self, op: u16) -> Option<String> {
        let Some(size) = Size::from_bits(op >> 6) else {
            let cc = cc_name(op >> 8);
            if op & 0x38 == 0x08 {
                let base = self.here();
                let disp = self.word()? as i16;
                let dest = self.branch_to(base.wrapping_add(disp as u32));
                return Some(format!("DB{cc} D{}, {dest}", op & 7));
            }
            return Some(format!("S{cc} {}", self.ea(op, Size::B, DATA_ALT)?));
        };
        let name = if op & 0x0100 != 0 { "SUBQ" } else { "ADDQ" };
        let ea = self.ea(op, size, size.restrict(DATA_ALT | AN))?;
        Some(format!("{name}.{} #${}, {ea}", size.name(), quick(op)))
    }

    fn shift(&mut self, op: u16) -> Option<String> {
        const KINDS: [&str; 4] = ["AS", "LS", "ROX", "RO"];
        let dir = if op & 0x0100 != 0 { 'L' } else { 'R' };
        let Some(size) = Size::from_bits(op >> 6) else {
            if op & 0x0800 != 0 {
                return None;
            }
            let kind = KINDS[((op >> 9) & 3) as usize];
            return Some(format!("{kind}{dir}.W {}", self.ea(op, Size::W, MEM_ALT)?));
        };
        let kind = KINDS[((op >> 3) & 3) as usize];
        let count = if op & 0x20 != 0 {
            format!("D{}", (op >> 9) & 7)
        } else {
            format!("#${}", quick(op))
        };
        Some(format!("{kind}{dir}.{} {count}, D{}", size.name(), op & 7))
    }
}

/// Three-bit immediate in bits 9-11, where 0 means 8.
fn quick(op: u16) -> u16 {
    match (op >> 9) & 7 { 0 => 8, n => n }
}

/// Operands of ABCD, SBCD, ADDX and SUBX.
fn reg_or_predec(op: u16) -> String {
    let (x, y) = ((op >> 9) & 7, op & 7);
    if op & 8 != 0 { format!("-(A{y}), -(A{x})") } else { format!("D{y}, D{x}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dis(bytes: &[u8]) -> String {
        disassemble(bytes, 0x1000).text
    }

    #[test]
    fn nop() {
        assert_eq!(dis(&[0x4E, 0x71]), "NOP");
    }

    #[test]
    fn rts() {
        assert_eq!(dis(&[0x4E, 0x75]), "RTS");
    }

    #[test]
    fn moveq() {
        // MOVEQ #42 (decimal) = #$2A (hex), D0  →  opcode 0x702A
        assert_eq!(dis(&[0x70, 0x2A]), "MOVEQ #$2A, D0");
        // Negative immediate: MOVEQ #-1, D0 → 0x70FF
        assert_eq!(dis(&[0x70, 0xFF]), "MOVEQ #-$1, D0");
    }

    #[test]
    fn move_l_dn_dn() {
        // MOVE.L D1, D2  →  0x2401
        assert_eq!(dis(&[0x24, 0x01]), "MOVE.L D1, D2");
    }

    #[test]
    fn bra_short() {
        // BRA +4  →  0x6004
        let r = disassemble(&[0x60, 0x04], 0x1000);
        assert_eq!(r.text, "BRA $001006");
        assert_eq!(r.size, 2);
    }

    #[test]
    fn bsr_long() {
        // BSR with 16-bit displacement
        let r = disassemble(&[0x61, 0x00, 0x01, 0x00], 0x1000);
        assert_eq!(r.text, "BSR $001102");
        assert_eq!(r.size, 4);
    }

    #[test]
    fn lea_abs_long() {
        // LEA ($12345678).l, A0  →  0x41F9 + 4-byte address
        let r = disassemble(&[0x41, 0xF9, 0x12, 0x34, 0x56, 0x78], 0x1000);
        assert_eq!(r.text, "LEA ($12345678).l, A0");
    }

    #[test]
    fn jsr_indirect() {
        // JSR (A0)  →  0x4E90
        assert_eq!(dis(&[0x4E, 0x90]), "JSR (A0)");
    }

    #[test]
    fn clr_w() {
        // CLR.W D3 →  0x4243
        assert_eq!(dis(&[0x42, 0x43]), "CLR.W D3");
    }

    #[test]
    fn add_l_dn_dn() {
        // ADD.L D2, D0 → 0xD082
        assert_eq!(dis(&[0xD0, 0x82]), "ADD.L D2, D0");
    }

    #[test]
    fn sub_w_imm() {
        // SUBI.W #4, D0 → 0x0440 0x0004
        assert_eq!(dis(&[0x04, 0x40, 0x00, 0x04]), "SUBI.W #$0004, D0");
    }

    #[test]
    fn dbne_loop() {
        let r = disassemble(&[0x56, 0xC8, 0xFF, 0xFA], 0x1000);
        assert_eq!(r.size, 4);
        assert!(r.text.starts_with("DBNE D0"));
    }

    #[test]
    fn range_disasm() {
        // NOP, RTS
        let bytes = [0x4E, 0x71, 0x4E, 0x75];
        let results = disassemble_range(&bytes, 0, 10);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].text, "NOP");
        assert_eq!(results[1].text, "RTS");
    }

    fn words(ws: &[u16]) -> Vec<u8> {
        ws.iter().flat_map(|w| w.to_be_bytes()).collect()
    }

    #[track_caller]
    fn check(ws: &[u16], text: &str) {
        let r = disassemble(&words(ws), 0x1000);
        assert_eq!(r.text, text);
        assert_eq!(r.size, ws.len() * 2, "{text}");
        assert_eq!(r.bytes, words(ws));
    }

    #[test]
    fn pc_relative_targets_count_from_the_extension_word() {
        check(&[0x4EBA, 0x0010], "JSR ($001012, PC)");
        check(&[0x4EFA, 0xFFFE], "JMP ($001000, PC)");
        check(&[0x41FA, 0x0100], "LEA ($001102, PC), A0");
        check(&[0x303B, 0x1804], "MOVE.W ($001006, PC, D1.l), D0");
        // The displacement is the second extension word here.
        check(&[0x083A, 0x0003, 0x0010], "BTST #$3, ($001014, PC)");
        check(&[0x4CBA, 0x0003, 0x0010], "MOVEM.W ($001014, PC), D0-D1");
    }

    #[test]
    fn static_targets() {
        let t = |ws: &[u16]| disassemble(&words(ws), 0x1000).target;
        assert_eq!(t(&[0x4EBA, 0x0010]), Some(0x1012));
        assert_eq!(t(&[0x4EF8, 0x8000]), Some(0xFF8000));
        assert_eq!(t(&[0x4EB9, 0x0001, 0x2345]), Some(0x12345));
        assert_eq!(t(&[0x6100, 0xF000]), Some(0x2));
        assert_eq!(t(&[0x6000, 0xE000]), Some(0xFFF002));
        assert_eq!(t(&[0x51C8, 0xFFFE]), Some(0x1000));
        assert_eq!(t(&[0x4E90]), None);
        assert_eq!(t(&[0x4EFB, 0x0000]), None);
        assert_eq!(t(&[0x41FA, 0x0010]), None); // LEA does not jump
    }

    #[test]
    fn move_destination_mode_is_not_confused_with_register() {
        check(&[0x3200], "MOVE.W D0, D1");
        check(&[0x3240], "MOVEA.W D0, A1");
        check(&[0x3040], "MOVEA.W D0, A0");
        check(&[0x2240], "MOVEA.L D0, A1");
    }

    #[test]
    fn immediate_length_follows_operand_size() {
        check(&[0x203C, 0x1234, 0x5678], "MOVE.L #$12345678, D0");
        check(&[0x103C, 0x0012], "MOVE.B #$12, D0");
        check(&[0xD1FC, 0x0000, 0x0010], "ADDA.L #$00000010, A0");
        check(
            &[0x23FC, 0x1234, 0x5678, 0x00FF, 0x0000],
            "MOVE.L #$12345678, ($00FF0000).l",
        );
    }

    #[test]
    fn index_register_size_and_displacements() {
        check(&[0x3030, 0x1008], "MOVE.W ($8, A0, D1.w), D0");
        check(&[0x3030, 0x98F8], "MOVE.W (-$8, A0, A1.l), D0");
        check(&[0x3028, 0x8000], "MOVE.W (-$8000, A0), D0");
        check(&[0x3038, 0xF700], "MOVE.W ($FFFFF700).w, D0");
        check(&[0x4E56, 0xFFF8], "LINK A6, #-$8");
        check(&[0x7080], "MOVEQ #-$80, D0"); // used to overflow
    }

    #[test]
    fn address_register_arithmetic_sizes() {
        check(&[0xD0C1], "ADDA.W D1, A0");
        check(&[0xD1C1], "ADDA.L D1, A0");
        check(&[0x90C1], "SUBA.W D1, A0");
        check(&[0x91C1], "SUBA.L D1, A0");
        check(&[0xB0C1], "CMPA.W D1, A0");
        check(&[0xB1C1], "CMPA.L D1, A0");
    }

    #[test]
    fn group_0() {
        check(&[0x0A40, 0x0001], "EORI.W #$0001, D0");
        check(&[0x0C00, 0x0001], "CMPI.B #$01, D0");
        check(&[0x003C, 0x0001], "ORI #$01, CCR");
        check(&[0x027C, 0xF8FF], "ANDI #$F8FF, SR");
        check(&[0x0A3C, 0x0010], "EORI #$10, CCR");
        check(&[0x0810, 0x000F], "BTST #$F, (A0)");
        check(&[0x0850, 0x0001], "BCHG #$1, (A0)");
        check(&[0x0890, 0x0001], "BCLR #$1, (A0)");
        check(&[0x08D0, 0x0001], "BSET #$1, (A0)");
        check(&[0x0300], "BTST D1, D0");
        check(&[0x0340], "BCHG D1, D0");
        check(&[0x0380], "BCLR D1, D0");
        check(&[0x03C0], "BSET D1, D0");
        check(&[0x0308, 0x0002], "MOVEP.W ($2, A0), D1");
        check(&[0x03C8, 0x0002], "MOVEP.L D1, ($2, A0)");
    }

    #[test]
    fn movem_register_lists() {
        check(&[0x48E7, 0xFFFE], "MOVEM.L D0-D7/A0-A6, -(A7)");
        check(&[0x4CDF, 0x7FFF], "MOVEM.L (A7)+, D0-D7/A0-A6");
        check(&[0x48A7, 0x8001], "MOVEM.W D0/A7, -(A7)");
        check(&[0x4890, 0x8035], "MOVEM.W D0/D2/D4-D5/A7, (A0)");
        check(&[0x4C90, 0x0000], "MOVEM.W (A0), #$0000");
    }

    #[test]
    fn group_4() {
        check(&[0x4000], "NEGX.B D0");
        check(&[0x40C0], "MOVE SR, D0");
        check(&[0x44C0], "MOVE D0, CCR");
        check(&[0x46FC, 0x2700], "MOVE #$2700, SR");
        check(&[0x4E60], "MOVE A0, USP");
        check(&[0x4E69], "MOVE USP, A1");
        check(&[0x4180], "CHK D0, D0");
        check(&[0x4800], "NBCD D0");
        check(&[0x4840], "SWAP D0");
        check(&[0x4850], "PEA (A0)");
        check(&[0x4AC0], "TAS D0");
        check(&[0x4AFC], "ILLEGAL");
        check(&[0x4E4F], "TRAP #$F");
        check(&[0x4E70], "RESET");
        check(&[0x4E72, 0x2700], "STOP #$2700");
    }

    #[test]
    fn extended_and_exchange_forms() {
        check(&[0xC300], "ABCD D0, D1");
        check(&[0x8308], "SBCD -(A0), -(A1)");
        check(&[0xD340], "ADDX.W D0, D1");
        check(&[0x9388], "SUBX.L -(A0), -(A1)");
        check(&[0xB348], "CMPM.W (A0)+, (A1)+");
        check(&[0xB340], "EOR.W D1, D0");
        check(&[0xC340], "EXG D1, D0");
        check(&[0xC348], "EXG A1, A0");
        check(&[0xC388], "EXG D1, A0");
        check(&[0xC390], "AND.L D1, (A0)");
    }

    #[test]
    fn shifts() {
        check(&[0xE340], "ASL.W #$1, D0");
        check(&[0xE048], "LSR.W #$8, D0");
        check(&[0xE350], "ROXL.W #$1, D0");
        check(&[0xE2B8], "ROR.L D1, D0");
        check(&[0xE3D0], "LSL.W (A0)");
        check(&[0xE6D0], "ROR.W (A0)");
    }

    #[test]
    fn conditions() {
        let names = [
            "T", "F", "HI", "LS", "CC", "CS", "NE", "EQ",
            "VC", "VS", "PL", "MI", "GE", "LT", "GT", "LE",
        ];
        for (cc, name) in names.iter().enumerate() {
            let cc = (cc as u16) << 8;
            check(&[0x50C0 | cc], &format!("S{name} D0"));
            check(&[0x50C8 | cc, 0xFFFE], &format!("DB{name} D0, $001000"));
            if cc >= 0x200 {
                check(&[0x6002 | cc], &format!("B{name} $001004"));
            }
        }
    }

    #[test]
    fn illegal_opcodes_are_data() {
        for op in [
            0x1048u16, // MOVEA.B
            0x1008,    // MOVE.B A0, D0
            0x3FC0, // MOVE.W to mode 7 register 7
            0x4E74, // RTD (68010)
            0x4E7A, // MOVEC (68010)
            0x42C0, // MOVE from CCR (68010)
            0x4A7C, // TST #imm (68020)
            0x4A48, // TST A0 (68020)
            0x0C3A, // CMPI to PC-relative (68020)
            0x4C00, // MULU.L (68020)
            0x5008, // ADDQ.B to An
            0x7100, // MOVEQ with bit 8 set
            0xE8D0, // bit field (68020)
            0xA000, 0xF000, 0x3E3F, 0x06C0,
        ] {
            let data = words(&[op, 0, 0, 0, 0]);
            let r = disassemble(&data, 0);
            assert_eq!((r.text, r.size), (format!("DC.W ${op:04X}"), 2));
        }
    }

    #[test]
    fn all_opcodes_all_truncations() {
        for op in 0..=0xFFFFu16 {
            for fill in [0u16, 0xFFFF, 0x8000] {
                let data = words(&[op, fill, fill, fill, fill]);
                let full = disassemble(&data, 0xFFFF_FFFE);
                assert!(matches!(full.size, 2 | 4 | 6 | 8 | 10), "{op:04X}");
                assert_eq!(full.bytes.len(), full.size);
                assert!(!full.text.starts_with("DC.W") || full.size == 2, "{op:04X}");
                for len in 0..data.len() {
                    let r = disassemble(&data[..len], 0);
                    if len >= full.size {
                        assert_eq!(r.size, full.size);
                    } else if len >= 2 {
                        assert_eq!((r.text, r.size), (format!("DC.W ${op:04X}"), 2));
                    }
                }
            }
        }
    }

    #[test]
    fn range_stays_in_sync_and_shows_a_cut_instruction_as_data() {
        let data = words(&[0x203C, 1, 2, 0x4E71, 0x4EB9, 0x0001]);
        let text: Vec<_> =
            disassemble_range(&data, 0, 10).into_iter().map(|r| (r.addr, r.text)).collect();
        assert_eq!(text, [
            (0, "MOVE.L #$00010002, D0".to_string()),
            (6, "NOP".into()),
            (8, "DC.W $4EB9".into()),
            (10, "DC.W $0001".into()),
        ]);
    }
}
