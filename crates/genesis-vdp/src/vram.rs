//! VDP memory: VRAM (64 KB), CRAM (128 B / 64 colours), VSRAM (80 B / 40 words)

use serde::{Deserialize, Serialize};

/// 64 KB Video RAM
#[derive(Serialize, Deserialize)]
pub struct Vram(#[serde(with = "genesis_core::state::bytes")] pub Box<[u8; 0x10000]>);

impl Default for Vram {
    fn default() -> Self { Vram(Box::new([0u8; 0x10000])) }
}

impl Vram {
    pub fn read_byte(&self, addr: u16) -> u8 { self.0[addr as usize] }
    pub fn write_byte(&mut self, addr: u16, val: u8) { self.0[addr as usize] = val; }

    pub fn read_word(&self, addr: u16) -> u16 {
        let a = (addr & 0xFFFE) as usize;
        ((self.0[a] as u16) << 8) | self.0[a + 1] as u16
    }
    /// Read 32 bits; `addr` must be a multiple of 4.
    pub fn read_long(&self, addr: u16) -> u32 {
        let a = (addr & 0xFFFC) as usize;
        u32::from_be_bytes([self.0[a], self.0[a + 1], self.0[a + 2], self.0[a + 3]])
    }
    pub fn write_word(&mut self, addr: u16, val: u16) {
        let a = (addr & 0xFFFE) as usize;
        self.0[a]     = (val >> 8) as u8;
        self.0[a + 1] = val as u8;
    }

    /// Read a 4-bit colour index from a tile row.
    /// tile_addr: base VRAM address of the 8×8 tile (32 bytes per tile)
    /// row: 0–7, col: 0–7
    pub fn tile_pixel(&self, tile_addr: u16, row: u8, col: u8, hflip: bool, vflip: bool) -> u8 {
        let r = if vflip { 7 - row } else { row };
        let c = if hflip { 7 - col } else { col };
        let byte_addr = tile_addr.wrapping_add(r as u16 * 4 + c as u16 / 2);
        let byte = self.0[byte_addr as usize & 0xFFFF];
        if c & 1 == 0 { byte >> 4 } else { byte & 0xF }
    }
}

/// Colour RAM — 64 entries of 16-bit Genesis colour (0000 BBB0 GGG0 RRR0)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cram(#[serde(with = "genesis_core::state::array")] pub [u16; 64]);

impl Default for Cram {
    fn default() -> Self {
        Cram([0; 64])
    }
}

impl Cram {
    /// CRAM is byte-addressed by the VDP port, but stores 64 word entries.
    /// Valid byte range is 0x00..0x7F.
    /// A0 is ignored for word access, so index = (addr >> 1) & 0x3F.
    pub fn write_word(&mut self, addr: u8, val: u16) {
        let idx = ((addr as usize) >> 1) & 0x3F;

        // Mega Drive color format:
        // 0000 BBB0 GGG0 RRR0
        self.0[idx] = val & 0x0EEE;
    }

    pub fn read_word(&self, addr: u8) -> u16 {
        let idx = ((addr as usize) >> 1) & 0x3F;
        self.0[idx]
    }

    pub fn get_rgba(&self, palette: u8, colour: u8) -> [u8; 4] {
        let idx = (((palette as usize) & 3) * 16 + ((colour as usize) & 0x0F)) & 0x3F;
        Self::to_rgba(self.0[idx])
    }

    pub fn to_rgba(word: u16) -> [u8; 4] {
        // CRAM word layout:
        // ---- BBB- GGG- RRR-
        let r = ((word >> 1) & 0x07) as usize;
        let g = ((word >> 5) & 0x07) as usize;
        let b = ((word >> 9) & 0x07) as usize;

        // Simple 3-bit to 8-bit expansion.
        // Good enough for debugging.
        const RAMP: [u8; 8] = [
            0x00, 0x24, 0x49, 0x6D,
            0x92, 0xB6, 0xDB, 0xFF,
        ];

        [RAMP[r], RAMP[g], RAMP[b], 0xFF]
    }
}

/// Vertical Scroll RAM — 40 × 16-bit words (one per 2-cell column pair)
#[derive(Serialize, Deserialize)]
pub struct Vsram(#[serde(with = "genesis_core::state::array")] pub [u16; 40]);

impl Default for Vsram {
    fn default() -> Self { Vsram([0u16; 40]) }
}

impl Vsram {
    pub fn write_word(&mut self, addr: u8, val: u16) {
        // The port addresses 64 words, of which the last 24 do not exist.
        if let Some(entry) = self.0.get_mut((addr >> 1 & 0x3F) as usize) { *entry = val; }
    }
    pub fn read_word(&self, addr: u8) -> u16 {
        self.0.get((addr >> 1 & 0x3F) as usize).copied().unwrap_or(0)
    }
    /// Get v-scroll for a given 2-cell column pair (plane A = even, plane B = odd idx)
    pub fn get(&self, plane_b: bool, col2: usize) -> u16 {
        let idx = (col2 * 2 + plane_b as usize) % 40;
        self.0[idx]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cram_colour_conversion() {
        // Pure red: R=7 → bits [3:1]=111 → 0x000E
        let red = 0x000E;
        let rgba = Cram::to_rgba(red);
        assert_eq!(rgba[0], 0xFF); // R full
        assert_eq!(rgba[1], 0x00); // G zero
        assert_eq!(rgba[2], 0x00); // B zero

        // Pure green: G=7 → bits [7:5]=111 → 0x00E0
        let green = 0x00E0;
        let rgba = Cram::to_rgba(green);
        assert_eq!(rgba[0], 0x00);
        assert_eq!(rgba[1], 0xFF);
        assert_eq!(rgba[2], 0x00);
    }

    #[test]
    fn vram_tile_pixel() {
        let mut vram = Vram::default();
        // Write a simple tile: first row = 0x12345678 (alternating nibbles)
        vram.0[0] = 0x12;
        vram.0[1] = 0x34;
        vram.0[2] = 0x56;
        vram.0[3] = 0x78;
        // Pixel (0,0) = upper nibble of byte 0 = 1
        assert_eq!(vram.tile_pixel(0, 0, 0, false, false), 1);
        // Pixel (0,1) = lower nibble of byte 0 = 2
        assert_eq!(vram.tile_pixel(0, 0, 1, false, false), 2);
        // With hflip: col=0 maps to c=7 → byte 3 lower nibble = 8
        assert_eq!(vram.tile_pixel(0, 0, 0, true, false), 8);
        // hflip col=7 maps to c=0 → byte 0 upper nibble = 1
        assert_eq!(vram.tile_pixel(0, 0, 7, true, false), 1);
    }

    #[test]
    fn vsram_plane_select() {
        let mut vs = Vsram::default();
        vs.0[0] = 100; vs.0[1] = 200;
        assert_eq!(vs.get(false, 0), 100); // plane A, col pair 0
        assert_eq!(vs.get(true,  0), 200); // plane B, col pair 0
    }
}
