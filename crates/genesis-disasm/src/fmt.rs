//! Text helpers shared by the decoder.

/// Signed value as Motorola hex: `$10`, `-$10`.
pub fn signed_hex(v: i32) -> String {
    if v < 0 { format!("-${:X}", v.unsigned_abs()) } else { format!("${v:X}") }
}

/// Address as shown in listings: the 68000 has a 24-bit address bus.
pub fn addr_hex(addr: u32) -> String {
    format!("${:06X}", addr & 0x00FF_FFFF)
}

/// Condition code name for the 4-bit `cc` field.
pub fn cc_name(cc: u16) -> &'static str {
    const NAMES: [&str; 16] = [
        "T", "F", "HI", "LS", "CC", "CS", "NE", "EQ",
        "VC", "VS", "PL", "MI", "GE", "LT", "GT", "LE",
    ];
    NAMES[(cc & 15) as usize]
}

/// MOVEM register list such as `D0-D2/A6`. Bit 0 of `mask` is D0 and bit 15
/// is A7; the caller must reverse the mask used by the `-(An)` form.
pub fn reg_list(mask: u16) -> String {
    if mask == 0 {
        return "#$0000".into();
    }
    let mut parts = Vec::new();
    for (bank, bits) in [('D', mask & 0xFF), ('A', mask >> 8)] {
        let mut r = 0;
        while r < 8 {
            if bits & (1 << r) == 0 {
                r += 1;
                continue;
            }
            let first = r;
            while r < 7 && bits & (1 << (r + 1)) != 0 {
                r += 1;
            }
            parts.push(if first == r {
                format!("{bank}{r}")
            } else {
                format!("{bank}{first}-{bank}{r}")
            });
            r += 1;
        }
    }
    parts.join("/")
}
