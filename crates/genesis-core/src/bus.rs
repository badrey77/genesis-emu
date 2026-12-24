use crate::error::Result;

/// The main system bus trait. Every device that can be read/written
/// implements this. The CPU holds a reference to a concrete Bus impl.
pub trait Bus {
    fn read_byte(&mut self, addr: u32) -> Result<u8>;
    fn write_byte(&mut self, addr: u32, val: u8) -> Result<()>;

    fn read_word(&mut self, addr: u32) -> Result<u16> {
        if addr & 1 != 0 {
            return Err(crate::error::GenesisError::Bus(
                format!("alignment: odd word read at {addr:#010X}")
            ));
        }
        let hi = self.read_byte(addr)? as u16;
        let lo = self.read_byte(addr + 1)? as u16;
        Ok((hi << 8) | lo)
    }

    fn write_word(&mut self, addr: u32, val: u16) -> Result<()> {
        if addr & 1 != 0 {
            return Err(crate::error::GenesisError::Bus(
                format!("alignment: odd word write at {addr:#010X}")
            ));
        }
        self.write_byte(addr, (val >> 8) as u8)?;
        self.write_byte(addr + 1, val as u8)
    }

    /// Write half of a TAS read-modify-write cycle. Buses that do not support
    /// the locked cycle (the Genesis is one) override this to drop the write.
    fn write_byte_tas(&mut self, addr: u32, val: u8) -> Result<()> {
        self.write_byte(addr, val)
    }

    fn read_long(&mut self, addr: u32) -> Result<u32> {
        let hi = self.read_word(addr)? as u32;
        let lo = self.read_word(addr + 2)? as u32;
        Ok((hi << 16) | lo)
    }

    fn write_long(&mut self, addr: u32, val: u32) -> Result<()> {
        self.write_word(addr, (val >> 16) as u16)?;
        self.write_word(addr + 2, val as u16)
    }
}
