use crate::error::{GenesisError, Result};

/// Sega Genesis ROM header (starts at 0x100 in the ROM image)
#[derive(Debug, Default)]
pub struct RomHeader {
    pub system_name:   String,   // "SEGA MEGA DRIVE" or "SEGA GENESIS"
    pub copyright:     String,
    pub domestic_name: String,
    pub overseas_name: String,
    pub serial:        String,
    pub checksum:      u16,
    pub device_support: String,
    pub rom_start:     u32,
    pub rom_end:       u32,
    pub ram_start:     u32,
    pub ram_end:       u32,
    pub region:        String,
    pub sram_present:  bool,
    pub sram_start:    u32,
    pub sram_end:      u32,
}

/// A loaded ROM cartridge.
#[derive(Default)]
pub struct Rom {
    pub data:   Vec<u8>,
    pub header: RomHeader,
    /// Hash of `data`; ties save states to their ROM.
    pub hash:   u64,
}

impl Rom {
    pub fn load(bytes: &[u8]) -> Result<Self> {
        let data = Self::strip_smd_header(bytes)?;

        if data.len() < 0x200 {
            return Err(GenesisError::Rom("ROM too small".into()));
        }

        let header = Self::parse_header(&data)?;
        let hash = crate::state::hash64(&data);
        Ok(Rom { data, header, hash })
    }

    /// SMD-format ROMs have a 512-byte header + interleaved bytes.
    /// Detect and strip/deinterleave automatically.
    fn strip_smd_header(bytes: &[u8]) -> Result<Vec<u8>> {
        // SMD magic: byte 8 == 0xAA, byte 9 == 0xBB, byte 1 == 0x03
        if bytes.len() > 512 && bytes[8] == 0xAA && bytes[9] == 0xBB && bytes[1] == 0x03 {
            let data = Self::deinterleave_smd(&bytes[512..])?;
            Ok(data)
        } else {
            Ok(bytes.to_vec())
        }
    }

    fn deinterleave_smd(data: &[u8]) -> Result<Vec<u8>> {
        let mut out = vec![0u8; data.len()];
        let block = 16 * 1024;
        let mut offset = 0;
        while offset + block <= data.len() {
            for i in 0..block / 2 {
                out[offset + i * 2 + 1] = data[offset + i];
                out[offset + i * 2]     = data[offset + block / 2 + i];
            }
            offset += block;
        }
        Ok(out)
    }

    fn parse_header(data: &[u8]) -> Result<RomHeader> {
        let s = |range: std::ops::Range<usize>| {
            String::from_utf8_lossy(&data[range]).trim().to_string()
        };
        let u32_be = |o: usize| {
            u32::from_be_bytes(data[o..o+4].try_into().unwrap())
        };
        let u16_be = |o: usize| {
            u16::from_be_bytes(data[o..o+2].try_into().unwrap())
        };

        // SRAM: magic "RA" (0x52 0x41) at 0x1B0 signals battery-backed SRAM
        let sram_present = data.len() > 0x1BC
            && data[0x1B0] == 0x52
            && data[0x1B1] == 0x41;
        let sram_start = if sram_present { u32_be(0x1B4) } else { 0 };
        let sram_end   = if sram_present { u32_be(0x1B8) } else { 0 };

        Ok(RomHeader {
            system_name:    s(0x100..0x110),
            copyright:      s(0x110..0x120),
            domestic_name:  s(0x120..0x150),
            overseas_name:  s(0x150..0x180),
            serial:         s(0x180..0x18E),
            checksum:       u16_be(0x18E),
            device_support: s(0x190..0x1A0),
            rom_start:      u32_be(0x1A0),
            rom_end:        u32_be(0x1A4),
            ram_start:      u32_be(0x1A8),
            ram_end:        u32_be(0x1AC),
            region:         s(0x1F0..0x1F3),
            sram_present,
            sram_start,
            sram_end,
        })
    }

    pub fn read_byte(&self, addr: u32) -> Result<u8> {
        let idx = addr as usize;
        if idx < self.data.len() {
            Ok(self.data[idx])
        } else {
            // ROM mirrors or open bus — return 0xFF
            Ok(0xFF)
        }
    }

    pub fn read_word(&self, addr: u32) -> Result<u16> {
        let hi = self.read_byte(addr)? as u16;
        let lo = self.read_byte(addr + 1)? as u16;
        Ok((hi << 8) | lo)
    }

    /// Verify ROM checksum (covers 0x200..=rom_end)
    pub fn verify_checksum(&self) -> bool {
        let sum: u16 = self.data[0x200..]
            .chunks(2)
            .map(|c| {
                let hi = *c.first().unwrap_or(&0) as u16;
                let lo = *c.get(1).unwrap_or(&0) as u16;
                (hi << 8) | lo
            })
            .fold(0u16, |acc, w| acc.wrapping_add(w));
        sum == self.header.checksum
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x400];
        // System name at 0x100
        let name = b"SEGA MEGA DRIVE ";
        rom[0x100..0x110].copy_from_slice(name);
        // ROM range
        rom[0x1A0..0x1A4].copy_from_slice(&0x000000u32.to_be_bytes());
        rom[0x1A4..0x1A8].copy_from_slice(&0x0003FFu32.to_be_bytes());
        // Checksum placeholder
        rom[0x18E..0x190].copy_from_slice(&0x0000u16.to_be_bytes());
        rom
    }

    #[test]
    fn load_minimal_rom() {
        let data = minimal_rom();
        let rom = Rom::load(&data).unwrap();
        assert_eq!(rom.header.system_name, "SEGA MEGA DRIVE");
    }

    #[test]
    fn read_byte_in_bounds() {
        let mut data = minimal_rom();
        data[0x42] = 0xDE;
        let rom = Rom::load(&data).unwrap();
        assert_eq!(rom.read_byte(0x42).unwrap(), 0xDE);
    }

    #[test]
    fn read_byte_out_of_bounds_returns_ff() {
        let data = minimal_rom();
        let rom = Rom::load(&data).unwrap();
        assert_eq!(rom.read_byte(0x8000).unwrap(), 0xFF);
    }
}
