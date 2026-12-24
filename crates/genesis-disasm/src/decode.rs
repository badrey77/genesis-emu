use super::fmt::ea_str;

/// Result of disassembling one instruction
#[derive(Debug, Clone)]
pub struct DisasmResult {
    /// Address this instruction was at
    pub addr: u32,
    /// Number of bytes consumed (2, 4, 6, or 8)
    pub size: usize,
    /// Human-readable mnemonic + operands
    pub text: String,
    /// Raw bytes for the instruction
    pub bytes: Vec<u8>,
}

/// Disassemble one M68000 instruction from `data` at offset 0,
/// treating it as if it's at `base_addr` in the address space.
pub fn disassemble(data: &[u8], base_addr: u32) -> DisasmResult {
    if data.len() < 2 {
        return DisasmResult {
            addr: base_addr,
            size: 2,
            text: "???".into(),
            bytes: data.to_vec(),
        };
    }

    let opword = u16::from_be_bytes([data[0], data[1]]);
    let ext = if data.len() > 2 { &data[2..] } else { &[] };

    let (text, size) = decode_opword(opword, ext, base_addr);

    DisasmResult {
        addr: base_addr,
        size,
        text,
        bytes: data[..size.min(data.len())].to_vec(),
    }
}

fn decode_opword(op: u16, ext: &[u8], pc: u32) -> (String, usize) {
    let word = |b: &[u8], off: usize| -> u16 {
        if b.len() >= off + 2 { u16::from_be_bytes([b[off], b[off+1]]) } else { 0 }
    };

    // Bits [15:12] = primary opcode group
    match op >> 12 {
        // ── 0x0xxx  Bit manipulation / MOVEP / Immediate ──────────────────
        0x0 => {
            let (op8, sz) = ((op >> 8) as u8, (op >> 6) & 3);
            if op == 0x003C { // ORI to CCR
                let imm = word(ext, 0) & 0xFF;
                return (format!("ORI #${imm:02X}, CCR"), 4);
            }
            if op == 0x007C { // ORI to SR
                let imm = word(ext, 0);
                return (format!("ORI #${imm:04X}, SR"), 4);
            }
            if op & 0xFF00 == 0x0600 { // ADDI
                let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
                return addi_family("ADDI", sz, ea_mode as u8, ea_reg as u8, ext, pc);
            }
            if op & 0xFF00 == 0x0400 { // SUBI
                let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
                return addi_family("SUBI", sz, ea_mode as u8, ea_reg as u8, ext, pc);
            }
            if op & 0xFF00 == 0x0200 { // ANDI
                let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
                return addi_family("ANDI", sz, ea_mode as u8, ea_reg as u8, ext, pc);
            }
            if op & 0xFF00 == 0x0000 { // ORI
                let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
                return addi_family("ORI", sz, ea_mode as u8, ea_reg as u8, ext, pc);
            }
            if op & 0xFFC0 == 0x0840 { // BCHG #imm
                let bit = word(ext, 0) & 31;
                let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
                let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext.get(2..).unwrap_or(&[]), pc);
                return (format!("BCHG #${bit}, {ea}"), 4 + ec);
            }
            if op & 0xFFC0 == 0x0800 { // BTST #imm
                let bit = word(ext, 0) & 31;
                let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
                let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext.get(2..).unwrap_or(&[]), pc);
                return (format!("BTST #${bit}, {ea}"), 4 + ec);
            }
            // BTST Dn
            if op8 & 0xC8 == 0x08 {
                let dn = (op >> 9) & 7;
                let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
                let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
                return (format!("BTST D{dn}, {ea}"), 2 + ec);
            }
            (format!("DC.W ${op:04X}"), 2)
        }

        // ── 0x1xxx  MOVE.B ────────────────────────────────────────────────
        0x1 => move_instr(op, ext, pc, "MOVE.B"),

        // ── 0x2xxx  MOVE.L ────────────────────────────────────────────────
        0x2 => {
            if (op >> 6) & 0x3F == 0x08 {
                // MOVEA.L
                let areg = (op >> 9) & 7;
                let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
                let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
                return (format!("MOVEA.L {ea}, A{areg}"), 2 + ec);
            }
            move_instr(op, ext, pc, "MOVE.L")
        }

        // ── 0x3xxx  MOVE.W ────────────────────────────────────────────────
        0x3 => {
            if (op >> 6) & 0x3F == 0x08 {
                let areg = (op >> 9) & 7;
                let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
                let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
                return (format!("MOVEA.W {ea}, A{areg}"), 2 + ec);
            }
            move_instr(op, ext, pc, "MOVE.W")
        }

        // ── 0x4xxx  Miscellaneous ─────────────────────────────────────────
        0x4 => misc_group(op, ext, pc),

        // ── 0x5xxx  ADDQ / SUBQ / Scc / DBcc ─────────────────────────────
        0x5 => {
            let data3 = ((op >> 9) & 7) as u8;
            let sz = (op >> 6) & 3;
            let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
            if sz == 3 {
                // Scc / DBcc
                let cond = (op >> 8) & 0xF;
                if ea_mode == 0b001 {
                    // DBcc Dn, disp
                    let disp = word(ext, 0) as i16;
                    let target = (pc as i64 + 2 + disp as i64) as u32;
                    return (format!("DB{} D{ea_reg}, ${target:06X}", cc_name(cond as u8)), 4);
                }
                let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
                return (format!("S{} {ea}", cc_name(cond as u8)), 2 + ec);
            }
            let sz_str = sz_suffix(sz as u8);
            let imm = if data3 == 0 { 8 } else { data3 };
            let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
            if op & 0x0100 == 0 {
                (format!("ADDQ.{sz_str} #${imm}, {ea}"), 2 + ec)
            } else {
                (format!("SUBQ.{sz_str} #${imm}, {ea}"), 2 + ec)
            }
        }

        // ── 0x6xxx  Bcc / BRA / BSR ──────────────────────────────────────
        0x6 => {
            let cond = (op >> 8) & 0xF;
            let disp8 = (op & 0xFF) as i8;
            let (disp, sz) = if disp8 == 0 {
                (word(ext, 0) as i16 as i32, 4)
            } else {
                (disp8 as i32, 2)
            };
            let target = (pc as i64 + 2 + disp as i64) as u32;
            let mnem = match cond {
                0x0 => "BRA",
                0x1 => "BSR",
                _   => cc_name(cond as u8),
            };
            let prefix = if cond >= 2 { "B" } else { "" };
            (format!("{prefix}{mnem} ${target:06X}"), sz)
        }

        // ── 0x7xxx  MOVEQ ────────────────────────────────────────────────
        0x7 => {
            let dn = (op >> 9) & 7;
            let imm = (op & 0xFF) as i8;
            let imm_str = if imm < 0 { format!("#$-{:X}", (-imm) as u8) } else { format!("#${:02X}", imm as u8) };
            (format!("MOVEQ {imm_str}, D{dn}"), 2)
        }

        // ── 0x8xxx  OR / DIVU / DIVS ─────────────────────────────────────
        0x8 => {
            let dn = (op >> 9) & 7;
            let sz = (op >> 6) & 3;
            let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
            if sz == 3 {
                let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
                return if op & 0x0100 != 0 {
                    (format!("DIVS {ea}, D{dn}"), 2 + ec)
                } else {
                    (format!("DIVU {ea}, D{dn}"), 2 + ec)
                };
            }
            let sz_str = sz_suffix(sz as u8);
            let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
            if op & 0x0100 != 0 {
                (format!("OR.{sz_str} D{dn}, {ea}"), 2 + ec)
            } else {
                (format!("OR.{sz_str} {ea}, D{dn}"), 2 + ec)
            }
        }

        // ── 0x9xxx  SUB / SUBA ───────────────────────────────────────────
        0x9 => add_sub_family("SUB", "SUBA", op, ext, pc),

        // ── 0xBxxx  CMP / CMPA / EOR ─────────────────────────────────────
        0xB => cmp_eor_family(op, ext, pc),

        // ── 0xCxxx  AND / MULU / MULS / EXG ─────────────────────────────
        0xC => {
            let dn = (op >> 9) & 7;
            let sz = (op >> 6) & 3;
            let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
            if sz == 3 {
                let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
                return if op & 0x0100 != 0 {
                    (format!("MULS {ea}, D{dn}"), 2 + ec)
                } else {
                    (format!("MULU {ea}, D{dn}"), 2 + ec)
                };
            }
            // EXG
            if sz == 1 && op & 0x00F8 == 0x0040 {
                return (format!("EXG D{dn}, D{ea_reg}"), 2);
            }
            if sz == 1 && op & 0x00F8 == 0x0048 {
                return (format!("EXG A{dn}, A{ea_reg}"), 2);
            }
            if sz == 1 && op & 0x00F8 == 0x0088 {
                return (format!("EXG D{dn}, A{ea_reg}"), 2);
            }
            let sz_str = sz_suffix(sz as u8);
            let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
            if op & 0x0100 != 0 {
                (format!("AND.{sz_str} D{dn}, {ea}"), 2 + ec)
            } else {
                (format!("AND.{sz_str} {ea}, D{dn}"), 2 + ec)
            }
        }

        // ── 0xDxxx  ADD / ADDA ───────────────────────────────────────────
        0xD => add_sub_family("ADD", "ADDA", op, ext, pc),

        // ── 0xExxx  Shift / Rotate ────────────────────────────────────────
        0xE => shift_rotate(op, ext, pc),

        _ => (format!("DC.W ${op:04X}"), 2),
    }
}

fn move_instr(op: u16, ext: &[u8], pc: u32, mnem: &str) -> (String, usize) {
    let dst_reg  = (op >> 9) & 7;
    let dst_mode = (op >> 6) & 7;
    let src_mode = (op >> 3) & 7;
    let src_reg  = op & 7;
    let (src, sc) = ea_str(src_mode as u8, src_reg as u8, ext, pc);
    let (dst, dc) = ea_str(dst_mode as u8, dst_reg as u8, &ext[sc..], pc);
    (format!("{mnem} {src}, {dst}"), 2 + sc + dc)
}

fn addi_family(mnem: &str, sz: u16, ea_mode: u8, ea_reg: u8, ext: &[u8], pc: u32) -> (String, usize) {
    let (imm_str, imm_size) = match sz {
        0 => (format!("#${:02X}", if ext.len()>=2{ext[1]}else{0}), 2),
        1 => {
            let v = if ext.len()>=2{u16::from_be_bytes([ext[0],ext[1]])}else{0};
            (format!("#${v:04X}"), 2)
        }
        2 => {
            let v = if ext.len()>=4{u32::from_be_bytes([ext[0],ext[1],ext[2],ext[3]])}else{0};
            (format!("#${v:08X}"), 4)
        }
        _ => ("#?".into(), 2),
    };
    let suffix = sz_suffix(sz as u8);
    let (ea, ec) = ea_str(ea_mode, ea_reg, &ext[imm_size..], pc);
    (format!("{mnem}.{suffix} {imm_str}, {ea}"), 2 + imm_size + ec)
}

fn misc_group(op: u16, ext: &[u8], pc: u32) -> (String, usize) {
    let word = |b: &[u8], off: usize| -> u16 {
        if b.len() >= off + 2 { u16::from_be_bytes([b[off], b[off+1]]) } else { 0 }
    };
    let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);

    match op {
        0x4E71 => return ("NOP".into(), 2),
        0x4E72 => {
            let w = word(ext, 0);
            return (format!("STOP #${w:04X}"), 4);
        }
        0x4E73 => return ("RTE".into(), 2),
        0x4E75 => return ("RTS".into(), 2),
        0x4E76 => return ("TRAPV".into(), 2),
        0x4E77 => return ("RTR".into(), 2),
        _ => {}
    }

    if op & 0xFF00 == 0x4E00 && op & 0x00C0 == 0x0040 {
        let dn = op & 7;
        return (format!("TRAP #${dn:X}"), 2);
    }
    if op & 0xFFF8 == 0x4E58 {
        let an = op & 7;
        return (format!("UNLK A{an}"), 2);
    }
    if op & 0xFFF8 == 0x4E50 {
        let an = op & 7;
        let disp = word(ext, 0) as i16;
        return (format!("LINK A{an}, #${disp}"), 4);
    }
    if op & 0xFFC0 == 0x4E80 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("JSR {ea}"), 2 + ec);
    }
    if op & 0xFFC0 == 0x4EC0 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("JMP {ea}"), 2 + ec);
    }
    if op & 0xFF00 == 0x4800 && (op >> 6) & 3 < 3 {
        let sz = (op >> 6) & 3;
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("NBCD.{} {ea}", sz_suffix(sz as u8)), 2 + ec);
    }
    if op & 0xFFC0 == 0x4200 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("CLR.B {ea}"), 2 + ec);
    }
    if op & 0xFFC0 == 0x4240 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("CLR.W {ea}"), 2 + ec);
    }
    if op & 0xFFC0 == 0x4280 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("CLR.L {ea}"), 2 + ec);
    }
    if op & 0xFFF8 == 0x4880 {
        let dn = op & 7;
        return (format!("EXT.W D{dn}"), 2);
    }
    if op & 0xFFF8 == 0x48C0 {
        let dn = op & 7;
        return (format!("EXT.L D{dn}"), 2);
    }
    if op & 0xFFC0 == 0x4600 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("NOT.B {ea}"), 2 + ec);
    }
    if op & 0xFFC0 == 0x4640 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("NOT.W {ea}"), 2 + ec);
    }
    if op & 0xFFC0 == 0x4680 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("NOT.L {ea}"), 2 + ec);
    }
    if op & 0xFFC0 == 0x4400 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("NEG.B {ea}"), 2 + ec);
    }
    if op & 0xFFC0 == 0x4440 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("NEG.W {ea}"), 2 + ec);
    }
    if op & 0xFFC0 == 0x4480 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("NEG.L {ea}"), 2 + ec);
    }
    // TST
    if op & 0xFF00 == 0x4A00 {
        let sz = (op >> 6) & 3;
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("TST.{} {ea}", sz_suffix(sz as u8)), 2 + ec);
    }
    // MOVEM
    if op & 0xFB80 == 0x4880 {
        let dir = if op & 0x0400 != 0 { "mem→reg" } else { "reg→mem" };
        let sz = if op & 0x0040 != 0 { "L" } else { "W" };
        let mask = word(ext, 0);
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, &ext[2..], pc);
        return (format!("MOVEM.{sz} #{mask:04X}, {ea} ; {dir}"), 4 + ec);
    }
    // LEA
    if op & 0xF1C0 == 0x41C0 {
        let an = (op >> 9) & 7;
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("LEA {ea}, A{an}"), 2 + ec);
    }
    // PEA
    if op & 0xFFC0 == 0x4840 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("PEA {ea}"), 2 + ec);
    }
    (format!("DC.W ${op:04X}"), 2)
}

fn add_sub_family(mnem: &str, mnem_a: &str, op: u16, ext: &[u8], pc: u32) -> (String, usize) {
    let dn = (op >> 9) & 7;
    let sz = (op >> 6) & 3;
    let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
    if sz == 3 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("{mnem_a}.L {ea}, A{dn}"), 2 + ec);
    }
    if sz == 7 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("{mnem_a}.W {ea}, A{dn}"), 2 + ec);
    }
    let sz_str = sz_suffix(sz as u8);
    let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
    if op & 0x0100 != 0 {
        (format!("{mnem}.{sz_str} D{dn}, {ea}"), 2 + ec)
    } else {
        (format!("{mnem}.{sz_str} {ea}, D{dn}"), 2 + ec)
    }
}

fn cmp_eor_family(op: u16, ext: &[u8], pc: u32) -> (String, usize) {
    let dn = (op >> 9) & 7;
    let sz = (op >> 6) & 3;
    let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
    if op & 0x0100 != 0 {
        // EOR
        let sz_str = sz_suffix(sz as u8);
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("EOR.{sz_str} D{dn}, {ea}"), 2 + ec);
    }
    if sz == 3 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("CMPA.L {ea}, A{dn}"), 2 + ec);
    }
    let sz_str = sz_suffix(sz as u8);
    let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
    (format!("CMP.{sz_str} {ea}, D{dn}"), 2 + ec)
}

fn shift_rotate(op: u16, ext: &[u8], pc: u32) -> (String, usize) {
    let dir = if op & 0x0100 != 0 { "L" } else { "R" };
    let sz = (op >> 6) & 3;
    let (ea_mode, ea_reg) = ((op >> 3) & 7, op & 7);
    let kind = match (op >> 3) & 0x18 | (op >> 11) & 6 {
        _ => match (op >> 9) & 3 {
            0 => "AS",
            1 => "LS",
            2 => "ROX",
            3 => "RO",
            _ => unreachable!(),
        }
    };
    // Memory shift (sz == 3)
    if sz == 3 {
        let (ea, ec) = ea_str(ea_mode as u8, ea_reg as u8, ext, pc);
        return (format!("{kind}{dir} {ea}"), 2 + ec);
    }
    let sz_str = sz_suffix(sz as u8);
    let count = (op >> 9) & 7;
    let dn = op & 7;
    if op & 0x0020 != 0 {
        // count in register
        (format!("{kind}{dir}.{sz_str} D{count}, D{dn}"), 2)
    } else {
        let count = if count == 0 { 8 } else { count };
        (format!("{kind}{dir}.{sz_str} #${count}, D{dn}"), 2)
    }
}

fn sz_suffix(sz: u8) -> &'static str {
    match sz { 0 => "B", 1 => "W", 2 => "L", _ => "?" }
}

fn cc_name(cc: u8) -> &'static str {
    match cc {
        0x0 => "T",  0x1 => "F",  0x2 => "HI", 0x3 => "LS",
        0x4 => "CC", 0x5 => "CS", 0x6 => "NE", 0x7 => "EQ",
        0x8 => "VC", 0x9 => "VS", 0xA => "PL", 0xB => "MI",
        0xC => "GE", 0xD => "LT", 0xE => "GT", 0xF => "LE",
        _ => "?",
    }
}

/// Disassemble a slice of bytes into multiple instructions
pub fn disassemble_range(data: &[u8], base_addr: u32, max_instrs: usize) -> Vec<DisasmResult> {
    let mut results = Vec::new();
    let mut offset = 0usize;
    while offset + 1 < data.len() && results.len() < max_instrs {
        let r = disassemble(&data[offset..], base_addr + offset as u32);
        offset += r.size.max(2);
        results.push(r);
    }
    results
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
        assert_eq!(dis(&[0x70, 0xFF]), "MOVEQ #$-1, D0");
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
}
