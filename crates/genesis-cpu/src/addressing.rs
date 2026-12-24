//! M68000 effective address resolution.
//!
//! Each addressing mode reads/writes a value from/to the bus.
//! Returns the resolved value AND the number of extension words consumed.

use genesis_core::{bus::Bus, error::{GenesisError, Result}};
use crate::registers::Registers;

/// The M68000 has a 24-bit external address bus.
/// All effective addresses are masked before reaching the bus.
#[inline(always)]
pub fn mask24(addr: u32) -> u32 { addr & 0x00FF_FFFF }

/// Size of an operand
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    Byte,
    Word,
    Long,
}

impl Size {
    pub fn bytes(self) -> u32 {
        match self { Size::Byte => 1, Size::Word => 2, Size::Long => 4 }
    }

    /// Mask to keep only the valid bits for this size
    pub fn mask(self) -> u32 {
        match self { Size::Byte => 0xFF, Size::Word => 0xFFFF, Size::Long => 0xFFFFFFFF }
    }

    /// Sign-extend a value of this size to i32
    pub fn sign_extend(self, val: u32) -> i32 {
        match self {
            Size::Byte => (val as u8) as i8 as i32,
            Size::Word => (val as u16) as i16 as i32,
            Size::Long => val as i32,
        }
    }
}

/// A resolved effective address — either a register slot or a memory address.
/// This lets us read AND write to the same EA without re-resolving.
#[derive(Debug, Clone, Copy)]
pub enum ResolvedEa {
    DataReg(usize),
    AddrReg(usize),
    Memory(u32),
    Immediate(u32), // read-only
}

/// Resolve an EA (mode, reg) from the current PC, advancing PC past extension words.
/// Returns (resolved_ea, cycles_for_ea).
pub fn resolve_ea(
    mode: u8,
    reg: u8,
    size: Size,
    regs: &mut Registers,
    bus: &mut impl Bus,
) -> Result<(ResolvedEa, u32)> {
    // A long operand takes a second bus access.
    let long = if size == Size::Long { 4 } else { 0 };
    match mode {
        // Dn
        0b000 => Ok((ResolvedEa::DataReg(reg as usize), 0)),

        // An
        0b001 => Ok((ResolvedEa::AddrReg(reg as usize), 0)),

        // (An)
        0b010 => Ok((ResolvedEa::Memory(regs.read_an(reg as usize)), 4 + long)),

        // (An)+  — post-increment
        0b011 => {
            let addr = regs.read_an(reg as usize);
            // SP increments by minimum 2 even for byte ops
            let inc = if size == Size::Byte && reg == 7 { 2 } else { size.bytes() };
            regs.write_an(reg as usize, addr.wrapping_add(inc));
            Ok((ResolvedEa::Memory(addr), 4 + long))
        }

        // -(An)  — pre-decrement
        0b100 => {
            let dec = if size == Size::Byte && reg == 7 { 2 } else { size.bytes() };
            let addr = regs.read_an(reg as usize).wrapping_sub(dec);
            regs.write_an(reg as usize, addr);
            Ok((ResolvedEa::Memory(addr), 6 + long))
        }

        // d16(An)
        0b101 => {
            let ext = bus.read_word(regs.pc)?;
            regs.pc = regs.pc.wrapping_add(2);
            let disp = ext as i16 as i32;
            let addr = (regs.read_an(reg as usize) as i32).wrapping_add(disp) as u32;
            Ok((ResolvedEa::Memory(addr), 8 + long))
        }

        // d8(An, Xn)
        0b110 => {
            let ext = bus.read_word(regs.pc)?;
            regs.pc = regs.pc.wrapping_add(2);
            let disp = (ext & 0xFF) as i8 as i32;
            let xn_reg = ((ext >> 12) & 7) as usize;
            let xn_long = ext & 0x0800 != 0;
            let xn_val = if ext & 0x8000 != 0 {
                // address register
                if xn_long { regs.read_an(xn_reg) as i32 }
                else { (regs.read_an(xn_reg) as i16) as i32 }
            } else {
                // data register
                if xn_long { regs.d[xn_reg] as i32 }
                else { (regs.d[xn_reg] as i16) as i32 }
            };
            let addr = (regs.read_an(reg as usize) as i32)
                .wrapping_add(xn_val)
                .wrapping_add(disp) as u32;
            Ok((ResolvedEa::Memory(addr), 10 + long))
        }

        0b111 => match reg {
            // (xxx).W
            0b000 => {
                let ext = bus.read_word(regs.pc)?;
                regs.pc = regs.pc.wrapping_add(2);
                let addr = ext as i16 as i32 as u32;
                Ok((ResolvedEa::Memory(addr), 8 + long))
            }
            // (xxx).L
            0b001 => {
                let addr = bus.read_long(regs.pc)?;
                regs.pc = regs.pc.wrapping_add(4);
                Ok((ResolvedEa::Memory(addr), 12 + long))
            }
            // d16(PC)
            0b010 => {
                let base_pc = regs.pc;
                let ext = bus.read_word(regs.pc)?;
                regs.pc = regs.pc.wrapping_add(2);
                let disp = ext as i16 as i32;
                let addr = (base_pc as i32).wrapping_add(disp) as u32;
                Ok((ResolvedEa::Memory(addr), 8 + long))
            }
            // d8(PC, Xn)
            0b011 => {
                let base_pc = regs.pc;
                let ext = bus.read_word(regs.pc)?;
                regs.pc = regs.pc.wrapping_add(2);
                let disp = (ext & 0xFF) as i8 as i32;
                let xn_reg = ((ext >> 12) & 7) as usize;
                let xn_long = ext & 0x0800 != 0;
                let xn_val = if ext & 0x8000 != 0 {
                    if xn_long { regs.read_an(xn_reg) as i32 }
                    else { (regs.read_an(xn_reg) as i16) as i32 }
                } else {
                    if xn_long { regs.d[xn_reg] as i32 }
                    else { (regs.d[xn_reg] as i16) as i32 }
                };
                let addr = (base_pc as i32).wrapping_add(xn_val).wrapping_add(disp) as u32;
                Ok((ResolvedEa::Memory(addr), 10 + long))
            }
            // #imm
            0b100 => {
                let val = match size {
                    Size::Byte => {
                        let w = bus.read_word(regs.pc)?;
                        regs.pc = regs.pc.wrapping_add(2);
                        (w & 0xFF) as u32
                    }
                    Size::Word => {
                        let w = bus.read_word(regs.pc)?;
                        regs.pc = regs.pc.wrapping_add(2);
                        w as u32
                    }
                    Size::Long => {
                        let l = bus.read_long(regs.pc)?;
                        regs.pc = regs.pc.wrapping_add(4);
                        l
                    }
                };
                Ok((ResolvedEa::Immediate(val), 4 + long))
            }
            _ => Err(GenesisError::Cpu(format!("Invalid EA mode=7 reg={reg}"))),
        },
        _ => Err(GenesisError::Cpu(format!("Invalid EA mode={mode}"))),
    }
}

/// Cycles LEA takes for a control addressing mode. PEA, JMP and JSR follow from
/// it; none of them access the operand itself.
pub fn lea_cycles(mode: u8, reg: u8) -> u32 {
    match (mode, reg) {
        (0b010, _) => 4,
        (0b110, _) | (0b111, 0b001 | 0b011) => 12,
        _ => 8,
    }
}

/// Read a value from a resolved EA
pub fn read_ea(ea: ResolvedEa, size: Size, regs: &Registers, bus: &mut impl Bus) -> Result<u32> {
    match ea {
        ResolvedEa::DataReg(n) => Ok(regs.d[n] & size.mask()),
        ResolvedEa::AddrReg(n) => Ok(regs.read_an(n) & size.mask()),
        ResolvedEa::Memory(addr) => {
            let masked = mask24(addr);
            match size {
                Size::Byte => bus.read_byte(masked).map(|v| v as u32),
                Size::Word => bus.read_word(masked).map(|v| v as u32).map_err(|e| {
                    // Annotate alignment errors with the unmasked address so exception frames are correct
                    if e.to_string().contains("alignment") {
                        genesis_core::error::GenesisError::Bus(
                            format!("alignment: odd word read at {masked:#010X}|unmasked={addr:#010X}")
                        )
                    } else { e }
                }),
                Size::Long => bus.read_long(masked).map_err(|e| {
                    if e.to_string().contains("alignment") {
                        genesis_core::error::GenesisError::Bus(
                            format!("alignment: odd word read at {masked:#010X}|unmasked={addr:#010X}")
                        )
                    } else { e }
                }),
            }
        }
        ResolvedEa::Immediate(v) => Ok(v),
    }
}

/// Write a value to a resolved EA
pub fn write_ea(ea: ResolvedEa, size: Size, val: u32, regs: &mut Registers, bus: &mut impl Bus) -> Result<()> {
    match ea {
        ResolvedEa::DataReg(n) => {
            // Only overwrite the low bytes, preserve upper bits for byte/word
            let mask = size.mask();
            regs.d[n] = (regs.d[n] & !mask) | (val & mask);
            Ok(())
        }
        ResolvedEa::AddrReg(n) => {
            // Address register writes are always sign-extended to 32 bits
            let v = match size {
                Size::Word => (val as i16) as i32 as u32,
                _ => val,
            };
            regs.write_an(n, v);
            Ok(())
        }
        ResolvedEa::Memory(addr) => {
            let masked = mask24(addr);
            match size {
                Size::Byte => bus.write_byte(masked, val as u8),
                Size::Word => bus.write_word(masked, val as u16).map_err(|e| {
                    if e.to_string().contains("alignment") {
                        genesis_core::error::GenesisError::Bus(
                            format!("alignment: odd word write at {masked:#010X}|unmasked={addr:#010X}")
                        )
                    } else { e }
                }),
                Size::Long => bus.write_long(masked, val).map_err(|e| {
                    if e.to_string().contains("alignment") {
                        genesis_core::error::GenesisError::Bus(
                            format!("alignment: odd word write at {masked:#010X}|unmasked={addr:#010X}")
                        )
                    } else { e }
                }),
            }
        }
        ResolvedEa::Immediate(_) => Err(GenesisError::Cpu("Write to immediate EA".into())),
    }
}
