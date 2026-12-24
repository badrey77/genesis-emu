/// Format an effective address for display
pub fn ea_str(mode: u8, reg: u8, ext: &[u8], pc: u32) -> (String, usize) {
    let mut consumed = 0usize;
    let word = |b: &[u8], off: usize| -> u16 {
        if b.len() >= off + 2 {
            u16::from_be_bytes([b[off], b[off+1]])
        } else { 0 }
    };
    let s = match mode {
        0b000 => format!("D{reg}"),
        0b001 => format!("A{reg}"),
        0b010 => format!("(A{reg})"),
        0b011 => format!("(A{reg})+"),
        0b100 => format!("-(A{reg})"),
        0b101 => {
            let disp = word(ext, 0) as i16;
            consumed = 2;
            format!("({disp}, A{reg})")
        }
        0b110 => {
            let w = word(ext, 0);
            consumed = 2;
            let dreg = (w >> 12) & 7;
            let disp = (w & 0xFF) as i8;
            if w & 0x8000 != 0 {
                format!("({disp}, A{reg}, A{dreg}.l)")
            } else {
                format!("({disp}, A{reg}, D{dreg}.w)")
            }
        }
        0b111 => match reg {
            0b000 => {
                let addr = word(ext, 0) as i16 as i32;
                consumed = 2;
                format!("(${addr:04X}).w")
            }
            0b001 => {
                let hi = word(ext, 0) as u32;
                let lo = word(ext, 2) as u32;
                consumed = 4;
                format!("(${:08X}).l", (hi << 16) | lo)
            }
            0b010 => {
                let disp = word(ext, 0) as i16;
                consumed = 2;
                let target = (pc as i64 + disp as i64) as u32;
                format!("(${target:06X}, PC)")
            }
            0b100 => {
                // Immediate — caller handles this specially
                consumed = 2;
                let imm = word(ext, 0);
                format!("#${imm:04X}")
            }
            _ => format!("?ea({mode},{reg})"),
        },
        _ => format!("?ea({mode},{reg})"),
    };
    (s, consumed)
}
