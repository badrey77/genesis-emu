use bitflags::bitflags;
use serde::{Deserialize, Serialize};

bitflags! {
    /// M68000 Status Register (SR)
    /// Upper byte = supervisor/interrupt mask, lower byte = CCR
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct StatusRegister: u16 {
        /// Carry
        const C = 0x0001;
        /// Overflow
        const V = 0x0002;
        /// Zero
        const Z = 0x0004;
        /// Negative
        const N = 0x0008;
        /// Extend
        const X = 0x0010;
        // Interrupt priority mask (bits 8-10)
        const I0 = 0x0100;
        const I1 = 0x0200;
        const I2 = 0x0400;
        /// Supervisor mode
        const S  = 0x2000;
        /// Trace mode
        const T  = 0x8000;
    }
}

impl StatusRegister {
    pub fn interrupt_mask(self) -> u8 {
        ((self.bits() >> 8) & 0x7) as u8
    }

    pub fn set_interrupt_mask(&mut self, level: u8) {
        let mask = (level as u16 & 0x7) << 8;
        *self = StatusRegister::from_bits_truncate(
            (self.bits() & !0x0700) | mask
        );
    }
}

/// Full M68000 register file
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Registers {
    /// Data registers D0–D7
    pub d: [u32; 8],
    /// Address registers A0–A6
    pub a: [u32; 7],
    /// User Stack Pointer (A7 in user mode)
    pub usp: u32,
    /// Supervisor Stack Pointer (A7 in supervisor mode)
    pub ssp: u32,
    /// Program Counter
    pub pc: u32,
    /// Status Register
    pub sr: StatusRegister,
}

impl Registers {
    pub fn new() -> Self {
        Registers {
            d: [0; 8],
            a: [0; 7],
            usp: 0,
            ssp: 0,
            pc: 0,
            sr: StatusRegister::from_bits_truncate(0x2700), // Supervisor, IPL=7
        }
    }

    /// Read address register An (handles A7 → SSP or USP based on mode)
    pub fn read_an(&self, n: usize) -> u32 {
        if n < 7 {
            self.a[n]
        } else if self.sr.contains(StatusRegister::S) {
            self.ssp
        } else {
            self.usp
        }
    }

    /// Write address register An
    pub fn write_an(&mut self, n: usize, val: u32) {
        if n < 7 {
            self.a[n] = val;
        } else if self.sr.contains(StatusRegister::S) {
            self.ssp = val;
        } else {
            self.usp = val;
        }
    }

    pub fn is_supervisor(&self) -> bool {
        self.sr.contains(StatusRegister::S)
    }
}

impl Default for Registers {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupt_mask_roundtrip() {
        let mut sr = StatusRegister::S;
        sr.set_interrupt_mask(6);
        assert_eq!(sr.interrupt_mask(), 6);
        sr.set_interrupt_mask(0);
        assert_eq!(sr.interrupt_mask(), 0);
    }

    #[test]
    fn a7_supervisor_routes_to_ssp() {
        let mut regs = Registers::new(); // starts in supervisor mode
        regs.ssp = 0xDEAD_BEEF;
        assert_eq!(regs.read_an(7), 0xDEAD_BEEF);
    }

    #[test]
    fn a7_user_routes_to_usp() {
        let mut regs = Registers::new();
        regs.sr.remove(StatusRegister::S);
        regs.usp = 0xCAFE_BABE;
        assert_eq!(regs.read_an(7), 0xCAFE_BABE);
    }
}
