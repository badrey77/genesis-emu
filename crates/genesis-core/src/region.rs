/// Genesis memory map regions (24-bit address space)
///
///  0x000000 – 0x3FFFFF  ROM (up to 4 MB)
///  0x400000 – 0x7FFFFF  Reserved / cartridge expansion
///  0x800000 – 0x9FFFFF  Reserved
///  0xA00000 – 0xA0FFFF  Z80 address space (bank window)
///  0xA10000 – 0xA1001F  I/O registers (controllers, version)
///  0xA11100 – 0xA11101  Z80 BUSREQ
///  0xA11200 – 0xA11201  Z80 RESET
///  0xC00000 – 0xC0001F  VDP registers & data ports
///  0xFF0000 – 0xFFFFFF  68K Work RAM (64 KB, mirrored)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    Rom,
    Z80Bus,
    Io,
    Z80BusReq,
    Z80Reset,
    Vdp,
    Ram,
    Invalid,
}

pub fn decode(addr: u32) -> Region {
    let addr = addr & 0xFF_FFFF; // 24-bit bus
    match addr {
        0x000000..=0x3FFFFF => Region::Rom,
        0xA00000..=0xA0FFFF => Region::Z80Bus,
        0xA10000..=0xA1001F => Region::Io,
        0xA11000..=0xA110FF => Region::Io,  // TMSS and misc I/O
        0xA11100..=0xA111FF => Region::Z80BusReq,
        0xA11200..=0xA112FF => Region::Z80Reset,
        0xA13000..=0xA130FF => Region::Io,  // TIME/CART register
        0xC00000..=0xC0001F => Region::Vdp,
        0xFF0000..=0xFFFFFF => Region::Ram,
        _ => Region::Io,  // Catch-all for unmapped I/O: return safe value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rom_region() {
        assert_eq!(decode(0x000000), Region::Rom);
        assert_eq!(decode(0x3FFFFF), Region::Rom);
    }

    #[test]
    fn ram_region() {
        assert_eq!(decode(0xFF0000), Region::Ram);
        assert_eq!(decode(0xFFFFFF), Region::Ram);
    }

    #[test]
    fn vdp_region() {
        assert_eq!(decode(0xC00000), Region::Vdp);
    }

    #[test]
    fn io_region() {
        assert_eq!(decode(0xA10000), Region::Io);
    }
}
