//! VDP DMA engine — three modes:
//!   Mode 0/1: 68K → VRAM/CRAM/VSRAM  (CPU fills VRAM from ROM/RAM)
//!   Mode 2:   VRAM fill               (fill VRAM with a single value)
//!   Mode 3:   VRAM copy               (copy within VRAM)

use super::vram::{Vram, Cram, Vsram};
use super::registers::VdpRegisters;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmaTarget { Vram, Cram, Vsram }

/// Execute a DMA transfer given bus access to ROM/RAM bytes.
/// `bus_read`: closure to read a byte from the 68K address space.
/// Returns number of bytes transferred.
pub fn dma_transfer<F>(
    regs: &mut VdpRegisters,
    vram: &mut Vram,
    cram: &mut Cram,
    vsram: &mut Vsram,
    target: DmaTarget,
    mut vram_addr: u16,
    auto_inc: u8,
    bus_read: F,
) -> u32
where
    F: Fn(u32) -> u8,
{
    let mode = regs.dma_mode();
    let mut length = regs.dma_length();
    if length == 0 { length = 0x10000; } // 0 = 65536

    let mut src = regs.dma_source();
    let mut transferred = 0u32;

    match mode {
        0 | 1 => {
            // 68K → VDP: transfer `length` words from the 68K address space.
            for _ in 0..length {
                let hi = bus_read(src)     as u16;
                let lo = bus_read(src + 1) as u16;
                let word = (hi << 8) | lo;
                write_vdp_word(vram, cram, vsram, target, vram_addr, word);
                vram_addr = vram_addr.wrapping_add(auto_inc as u16);
                src = src.wrapping_add(2);
                transferred += 2;
            }
        }
        2 => {
            // VRAM fill is initiated by a write to the VDP data port, not by
            // execute_dma().  decode_access_cmd() sets dma_fill_pending instead
            // of pending_dma, so this branch is unreachable through normal flow.
            debug_assert!(false, "DMA mode 2 (fill) must be handled via dma_fill(), not dma_transfer()");
        }
        3 => {
            // VRAM copy — source address is a raw VRAM byte address from R21/R22
            // (not shifted, unlike the 68K source address in dma_source()).
            let src_addr = (regs.raw[21] as u16) | ((regs.raw[22] as u16) << 8);
            let mut s = src_addr;
            for _ in 0..length {
                // Byte accesses reach the other byte of the word, as in fills.
                let byte = vram.read_byte(s ^ 1);
                vram.write_byte(vram_addr ^ 1, byte);
                s = s.wrapping_add(1);
                vram_addr = vram_addr.wrapping_add(auto_inc as u16);
                transferred += 1;
            }
        }
        _ => {}
    }

    // Clear DMA length after transfer
    regs.raw[19] = 0;
    regs.raw[20] = 0;

    transferred
}

/// VRAM fill with a specific fill byte, after the word that starts it has been
/// written to `vram_addr`. Each byte goes to the other half of the word it is
/// addressed to, which shows when the increment is 2: Thunder Force IV fills
/// the two halves of its tile map entries separately. Returns the address
/// after the fill.
pub fn dma_fill(
    regs: &mut VdpRegisters,
    vram: &mut Vram,
    mut vram_addr: u16,
    auto_inc: u8,
    fill_byte: u8,
) -> u16 {
    let mut length = regs.dma_length();
    if length == 0 { length = 0x10000; }

    vram_addr = vram_addr.wrapping_add(auto_inc as u16);
    for _ in 0..length {
        vram.write_byte(vram_addr ^ 1, fill_byte);
        vram_addr = vram_addr.wrapping_add(auto_inc as u16);
    }

    regs.raw[19] = 0;
    regs.raw[20] = 0;

    vram_addr
}

fn write_vdp_word(
    vram: &mut Vram, cram: &mut Cram, vsram: &mut Vsram,
    target: DmaTarget, addr: u16, val: u16,
) {
    match target {
        DmaTarget::Vram  => vram.write_word(addr, val),
        DmaTarget::Cram  => cram.write_word(addr as u8, val),
        DmaTarget::Vsram => vsram.write_word(addr as u8, val),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_regs(mode: u8, length: u16, src_word_addr: u32) -> VdpRegisters {
        let mut regs = VdpRegisters::default();
        regs.raw[15] = 2;                                      // auto-inc = 2
        regs.raw[19] = (length & 0xFF) as u8;
        regs.raw[20] = (length >> 8) as u8;
        // Source address: stored as (byte_addr >> 1), split across R21/R22/R23
        let src = src_word_addr;
        regs.raw[21] = (src & 0xFF) as u8;
        regs.raw[22] = ((src >> 8) & 0xFF) as u8;
        regs.raw[23] = (mode << 6) | (((src >> 16) & 0x3F) as u8);
        regs
    }

    #[test]
    fn mode01_transfers_words_from_closure() {
        let mut regs  = make_regs(0, 4, 0); // 4 words = 8 bytes
        let mut vram  = Vram::default();
        let mut cram  = Cram::default();
        let mut vsram = Vsram::default();
        // Source bytes: 0x11,0x22,0x33,0x44,0x55,0x66,0x77,0x88
        let src_data = [0x11u8,0x22,0x33,0x44,0x55,0x66,0x77,0x88];
        let n = dma_transfer(
            &mut regs, &mut vram, &mut cram, &mut vsram,
            DmaTarget::Vram, 0x0000, 2,
            |addr| src_data[addr as usize],
        );
        assert_eq!(n, 8);
        assert_eq!(vram.read_word(0x0000), 0x1122);
        assert_eq!(vram.read_word(0x0002), 0x3344);
        assert_eq!(vram.read_word(0x0004), 0x5566);
        assert_eq!(vram.read_word(0x0006), 0x7788);
    }

    #[test]
    fn mode01_length_zero_means_65536_words() {
        let mut regs  = make_regs(0, 0, 0); // 0 → 65536 words
        let mut vram  = Vram::default();
        let mut cram  = Cram::default();
        let mut vsram = Vsram::default();
        let n = dma_transfer(
            &mut regs, &mut vram, &mut cram, &mut vsram,
            DmaTarget::Vram, 0x0000, 2,
            |_| 0xAB,
        );
        assert_eq!(n, 65536 * 2);
    }

    #[test]
    fn mode01_length_registers_cleared_after_transfer() {
        let mut regs  = make_regs(0, 8, 0);
        let mut vram  = Vram::default();
        let mut cram  = Cram::default();
        let mut vsram = Vsram::default();
        dma_transfer(&mut regs, &mut vram, &mut cram, &mut vsram,
            DmaTarget::Vram, 0x0000, 2, |_| 0);
        assert_eq!(regs.dma_length(), 0);
    }

    #[test]
    fn mode3_copies_within_vram() {
        let mut regs  = VdpRegisters::default();
        regs.raw[15] = 1;          // auto-inc = 1
        regs.raw[19] = 4;          // length = 4 bytes
        regs.raw[20] = 0;
        regs.raw[21] = 0x00;       // src byte addr = 0x0010
        regs.raw[22] = 0x10;
        regs.raw[23] = 0b1100_0000; // mode = 3, src high bits = 0

        let mut vram  = Vram::default();
        let mut cram  = Cram::default();
        let mut vsram = Vsram::default();
        // Pre-fill source region
        vram.write_byte(0x1000, 0xAA);
        vram.write_byte(0x1001, 0xBB);
        vram.write_byte(0x1002, 0xCC);
        vram.write_byte(0x1003, 0xDD);

        dma_transfer(&mut regs, &mut vram, &mut cram, &mut vsram,
            DmaTarget::Vram, 0x2000, 1, |_| 0);

        assert_eq!(vram.read_byte(0x2000), 0xAA);
        assert_eq!(vram.read_byte(0x2001), 0xBB);
        assert_eq!(vram.read_byte(0x2002), 0xCC);
        assert_eq!(vram.read_byte(0x2003), 0xDD);
    }

    /// Fill as a game does, over VRAM holding 0x11, and return the first bytes.
    fn filled(addr: u16, inc: u8, length: u8, word: u16) -> (Vec<u8>, u16) {
        let mut regs = VdpRegisters::default();
        regs.raw[19] = length;
        let mut vram = Vram::default();
        for i in 0..32 { vram.write_byte(i, 0x11); }
        vram.write_word(addr, word);
        let end = dma_fill(&mut regs, &mut vram, addr, inc, (word >> 8) as u8);
        assert_eq!(regs.dma_length(), 0);
        ((0..12).map(|i| vram.read_byte(i)).collect(), end)
    }

    #[test]
    fn dma_fill_covers_a_range() {
        // Games ask for one byte less than the size.
        let (bytes, end) = filled(0, 1, 7, 0xABAB);
        assert_eq!(bytes, [0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0x11, 0x11, 0x11, 0x11]);
        assert_eq!(end, 8);
    }

    #[test]
    fn dma_fill_by_words_writes_the_other_half() {
        let (bytes, end) = filled(0, 2, 3, 0xABCD);
        assert_eq!(bytes, [0xAB, 0xCD, 0x11, 0xAB, 0x11, 0xAB, 0x11, 0xAB, 0x11, 0x11, 0x11, 0x11]);
        assert_eq!(end, 8);
    }

    #[test]
    fn dma_fill_length_zero_means_65536() {
        let mut vram = Vram::default();
        dma_fill(&mut VdpRegisters::default(), &mut vram, 0, 1, 0xFF);
        assert!((0..=0xFFFF).all(|i| vram.read_byte(i) == 0xFF));
    }
}
