//! M68000 CPU — fetch/decode/execute loop.
//!
//! The CPU holds registers and drives the bus. Each call to `step()`
//! executes one instruction and returns the number of cycles consumed.
//!
//! Interrupt handling: call `interrupt(level)` to assert an IPL line.
//! The CPU will take the exception at the start of the next `step()`.

use genesis_core::{bus::Bus, error::{GenesisError, Result}};
use serde::{Deserialize, Serialize};
use crate::{
    addressing::Size,
    instructions::{*, FaultType},
    registers::Registers,
};

#[derive(Serialize, Deserialize)]
pub struct Cpu {
    pub regs:           Registers,
    pub cycles:         u64,
    pub halted:         bool,
    pub pending_irq:    Option<u8>, // interrupt level 1–7
    pub current_ir:     u16,        // last fetched instruction word (for address error frames)
    pub instruction_pc: u32,        // PC of current instruction (before fetch)
    pub pre_instr_sr: u16,          // SR before current instruction (for address error recovery)
}

impl Cpu {
    /// Create a new CPU and initialise from reset vectors in the bus.
    pub fn new(bus: &mut impl Bus) -> Result<Self> {
        let mut regs = Registers::new();
        // Reset vector: [0x00] = initial SSP, [0x04] = initial PC
        regs.ssp = bus.read_long(0x000000)?;
        regs.pc  = bus.read_long(0x000004)?;
        regs.write_an(7, regs.ssp);
        Ok(Cpu { regs, cycles: 0, halted: false, pending_irq: None, current_ir: 0, instruction_pc: 0, pre_instr_sr: 0 })
    }

    /// Assert an interrupt at `level` (1–7). Level 7 is non-maskable.
    /// Keep the highest pending interrupt; do not let lower IRQs overwrite higher ones.
    pub fn interrupt(&mut self, level: u8) {
        if !(1..=7).contains(&level) {
            return;
        }

        match self.pending_irq {
            Some(old) if old >= level => {
                // Keep the stronger/equal pending interrupt.
            }
            _ => {
                self.pending_irq = Some(level);
            }
        }
    }

    /// Execute one instruction. Returns cycles consumed.
    pub fn step(&mut self, bus: &mut impl Bus) -> Result<u32> {
        // Check pending interrupt FIRST — even if halted (STOP wakes on interrupt)
        if let Some(level) = self.pending_irq {
            let mask = self.regs.sr.interrupt_mask();

            if level == 7 || level > mask {
                self.pending_irq = None;

                return self.take_interrupt(level, bus);
            }
        }

        if self.halted {
            return Ok(4);
        }

        let mut cycles = match self.execute_one(bus) {
            Ok(c) => c,
            Err(GenesisError::Cpu(ref msg)) if msg == "STOP" => {
                // STOP instruction: halt CPU until interrupt
                self.halted = true;
                4
            }
            Err(GenesisError::Bus(ref msg)) if msg.contains("alignment") => {
                // Error format: "alignment: odd word read at 0xMASKED|unmasked=0xFULL"
                // Use the unmasked (full 32-bit) fault address for the exception frame
                let bad_addr = if let Some(ui) = msg.find("unmasked=0x") {
                    u32::from_str_radix(
                        msg[ui+11..].trim_end_matches(|c: char| !c.is_ascii_hexdigit()),
                        16
                    ).unwrap_or(self.regs.pc)
                } else {
                    msg.find("0x")
                        .and_then(|i| u32::from_str_radix(msg[i+2..].trim_end_matches(|c: char| !c.is_ascii_hexdigit()), 16).ok())
                        .unwrap_or(self.regs.pc)
                };
                let fault = if msg.contains("write") {
                    FaultType::DataWrite
                } else {
                    FaultType::DataRead
                };
                let ir = self.current_ir;
                // M68000 address error frame PC = regs.pc - 2 (pipeline look-ahead by one word)
                // At fault time, regs.pc points past all extension words, minus 2 = last fetched
                self.regs.pc = self.regs.pc.wrapping_sub(2);
                push_exception_with_fault(&mut self.regs, bus, 3, bad_addr, ir, fault)?;
                50
            }
            Err(e) => return Err(e),
        };

        // If execute_one left PC at an odd address, take the address error immediately.
        if self.regs.pc & 1 != 0 {
            let bad_pc = self.regs.pc;
            let ir = self.current_ir;
            self.regs.pc = bad_pc.wrapping_sub(4);
            push_exception_with_fault(&mut self.regs, bus, 3, bad_pc, ir, FaultType::InstructionFetch)?;
            // The jump did not get to refill the prefetch queue (8 cycles).
            cycles += 42;
        }

        self.cycles += cycles as u64;
        Ok(cycles)
    }

    fn take_interrupt(&mut self, level: u8, bus: &mut impl Bus) -> Result<u32> {
        self.halted = false;

        let vector = 24 + level as u32;
        push_exception(&mut self.regs, bus, vector)?;
        self.regs.sr.set_interrupt_mask(level);

        Ok(44)
    }

    fn execute_one(&mut self, bus: &mut impl Bus) -> Result<u32> {
        let pc   = self.regs.pc;
        self.instruction_pc = pc;
        self.pre_instr_sr = self.regs.sr.bits(); // save SR for address error recovery
        // PC must be even — odd PC is an address error
        if pc & 1 != 0 {
            // Instruction fetch from odd address: frame PC = fault_addr - 4 (M68000 pipeline)
            self.regs.pc = pc.wrapping_sub(4);
            push_exception_with_fault(&mut self.regs, bus, 3, pc, 0, FaultType::InstructionFetch)?;
            return Ok(50);
        }
        let op   = bus.read_word(pc)?;
        self.regs.pc = pc.wrapping_add(2);
        self.current_ir = op;

        // Exceptions that stack the address of the offending instruction itself.
        let trap = if !self.regs.is_supervisor() && is_privileged(op) {
            Some(8) // privilege violation
        } else {
            match op >> 12 {
                0xA => Some(10),                // line-A emulator
                0xF => Some(11),                // line-F emulator
                _ if op == 0x4AFC => Some(4),   // ILLEGAL
                _ => None,
            }
        };
        if let Some(vector) = trap {
            self.regs.pc = pc;
            push_exception(&mut self.regs, bus, vector)?;
            return Ok(34);
        }

        let cycles = match op >> 12 {
            // ── 0x0xxx ── Bit ops / Immediate ALU ──────────────────────────
            0x0 => self.decode_group0(op, bus)?,

            // ── 0x1/2/3xxx ── MOVE ─────────────────────────────────────────
            0x1 => exec_move(op, Size::Byte, &mut self.regs, bus)?,
            0x2 => {
                if (op >> 6) & 7 == 1 {  // dst_mode == 001 = An = MOVEA
                    exec_movea(op, Size::Long, &mut self.regs, bus)?
                } else {
                    exec_move(op, Size::Long, &mut self.regs, bus)?
                }
            }
            0x3 => {
                if (op >> 6) & 7 == 1 {  // dst_mode == 001 = An = MOVEA
                    exec_movea(op, Size::Word, &mut self.regs, bus)?
                } else {
                    exec_move(op, Size::Word, &mut self.regs, bus)?
                }
            }

            // ── 0x4xxx ── Misc ─────────────────────────────────────────────
            0x4 => self.decode_group4(op, bus)?,

            // ── 0x5xxx ── ADDQ/SUBQ/Scc/DBcc ──────────────────────────────
            0x5 => {
                let sz = (op >> 6) & 3;
                if sz == 3 {
                    if ((op >> 3) & 7) == 1 {
                        exec_dbcc(op, &mut self.regs, bus)?
                    } else {
                        exec_scc(op, &mut self.regs, bus)?
                    }
                } else {
                    let size = decode_size(sz as u8)?;
                    exec_addq_subq(op, size, &mut self.regs, bus)?
                }
            }

            // ── 0x6xxx ── Bcc/BRA/BSR ─────────────────────────────────────
            0x6 => exec_branch(op, &mut self.regs, bus)?,

            // ── 0x7xxx ── MOVEQ ───────────────────────────────────────────
            0x7 => exec_moveq(op, &mut self.regs)?,

            // ── 0x8xxx ── OR/DIVU/DIVS/SBCD ──────────────────────────────
            0x8 => {
                let sz = (op >> 6) & 3;
                if sz == 3 {
                    if op & 0x0100 != 0 { exec_divs(op, &mut self.regs, bus)? }
                    else { exec_divu(op, &mut self.regs, bus)? }
                } else if op & 0x01F0 == 0x0100 {
                    // SBCD: bit8=1, bits[6:4]=000 — register or predecrement
                    exec_sbcd(op, &mut self.regs, bus)?
                } else {
                    exec_alu(op, decode_size(sz as u8)?, &mut self.regs, bus)?
                }
            }

            // ── 0x9xxx ── SUB/SUBA/SUBX ──────────────────────────────────
            0x9 => {
                let sz = (op >> 6) & 3;
                if sz == 3 {
                    let size = if (op >> 8) & 1 == 1 { Size::Long } else { Size::Word };
                    exec_adda_suba(op, size, &mut self.regs, bus)?
                } else if op & 0x0130 == 0x0100 {
                    exec_subx(op, decode_size(sz as u8)?, &mut self.regs, bus)?
                } else {
                    exec_alu(op, decode_size(sz as u8)?, &mut self.regs, bus)?
                }
            }

            // ── 0xBxxx ── CMP/CMPA/CMPM/EOR ──────────────────────────────
            0xB => {
                let sz = (op >> 6) & 3;
                if sz == 3 {
                    // CMPA: bit 8 = 0 → .w, bit 8 = 1 → .l
                    let size = if (op >> 8) & 1 == 1 { Size::Long } else { Size::Word };
                    exec_cmpa(op, size, &mut self.regs, bus)?
                } else if op & 0x0100 != 0 && (op >> 3) & 7 == 0b001 {
                    // CMPM: bit8=1, bits5:3=001 (An register mode)
                    exec_cmpm(op, decode_size(sz as u8)?, &mut self.regs, bus)?
                } else if op & 0x0100 != 0 {
                    exec_alu(op, decode_size(sz as u8)?, &mut self.regs, bus)? // EOR
                } else {
                    exec_cmp(op, decode_size(sz as u8)?, &mut self.regs, bus)?
                }
            }

            // ── 0xCxxx ── AND/MULU/MULS/EXG/ABCD ────────────────────────
            0xC => {
                let sz = (op >> 6) & 3;
                if sz == 3 {
                    if op & 0x0100 != 0 { exec_muls(op, &mut self.regs, bus)? }
                    else { exec_mulu(op, &mut self.regs, bus)? }
                } else if op & 0x01F0 == 0x0100 {
                    // ABCD: bit8=1, bits[6:4]=000 — register or predecrement
                    exec_abcd(op, &mut self.regs, bus)?
                } else if op & 0x0100 != 0 && matches!((op >> 3) & 0x1F, 0x08 | 0x09 | 0x11) {
                    exec_exg(op, &mut self.regs)?
                } else {
                    exec_alu(op, decode_size(sz as u8)?, &mut self.regs, bus)?
                }
            }

            // ── 0xDxxx ── ADD/ADDA/ADDX ──────────────────────────────────
            0xD => {
                let sz = (op >> 6) & 3;
                if sz == 3 {
                    let size = if (op >> 8) & 1 == 1 { Size::Long } else { Size::Word };
                    exec_adda_suba(op, size, &mut self.regs, bus)?
                } else if op & 0x0130 == 0x0100 {
                    exec_addx(op, decode_size(sz as u8)?, &mut self.regs, bus)?
                } else {
                    exec_alu(op, decode_size(sz as u8)?, &mut self.regs, bus)?
                }
            }

            // ── 0xExxx ── Shift/Rotate ────────────────────────────────────
            0xE => {
                let sz = (op >> 6) & 3;
                let size = if sz == 3 { Size::Word } else { decode_size(sz as u8)? };
                exec_shift(op, size, &mut self.regs, bus)?
            }

            _ => {
                return Err(GenesisError::Cpu(
                    format!("Unimplemented opcode ${op:04X} at ${pc:06X}")
                ));
            }
        };

        Ok(cycles)
    }

    fn decode_group0(&mut self, op: u16, bus: &mut impl Bus) -> Result<u32> {
        // ORI/ANDI/EORI to CCR (byte form: op & 0xFF = 0x3C)
        if op == 0x003C { return exec_imm_to_ccr(op, &mut self.regs, bus); } // ORI to CCR
        if op == 0x023C { return exec_imm_to_ccr(op, &mut self.regs, bus); } // ANDI to CCR
        if op == 0x0A3C { return exec_imm_to_ccr(op, &mut self.regs, bus); } // EORI to CCR

        // ORI/ANDI/EORI to SR (word form: op & 0xFF = 0x7C)
        if op == 0x007C { return exec_imm_to_sr(op, &mut self.regs, bus); }  // ORI to SR
        if op == 0x027C { return exec_imm_to_sr(op, &mut self.regs, bus); }  // ANDI to SR
        if op == 0x0A7C { return exec_imm_to_sr(op, &mut self.regs, bus); }  // EORI to SR

        // Bit ops MUST come before immediate ALU — 0x08xx overlaps with ORI patterns
        // BTST/BCHG/BCLR/BSET #imm: 0x0800–0x0BFF
        // BTST/BCHG/BCLR/BSET Dn:   0x0100/0x0140/0x0180/0x01C0
        if op & 0xFF00 == 0x0800 || op & 0xFF00 == 0x0840
           || op & 0xFF00 == 0x0880 || op & 0xFF00 == 0x08C0 {
            return exec_bit_op(op, &mut self.regs, bus);
        }

        // MOVEP: 0000_ddd1_uu001_aaa where uu=00(word to mem),01(long to mem),
        //                                        10(word from mem),11(long from mem)
        // Pattern: op & 0x0138 == 0x0108 (bit8=1, bits[5:3]=001)
        if op & 0x0138 == 0x0108 {
            return exec_movep(op, &mut self.regs, bus);
        }

        if op & 0xF100 == 0x0100 {
            return exec_bit_op(op, &mut self.regs, bus);
        }

        // Immediate ALU: ORI/ANDI/SUBI/ADDI/EORI/CMPI
        if op & 0xF100 == 0x0000 || op & 0xFF00 == 0x0600
           || op & 0xFF00 == 0x0400 || op & 0xFF00 == 0x0200
           || op & 0xFF00 == 0x0A00 || op & 0xFF00 == 0x0C00
        {
            let sz = (op >> 6) & 3;
            if sz < 3 {
                return exec_imm_alu(op, decode_size(sz as u8)?, &mut self.regs, bus);
            }
        }


        Err(GenesisError::Cpu(format!("Group0 unimplemented: ${op:04X}")))
    }

    fn decode_group4(&mut self, op: u16, bus: &mut impl Bus) -> Result<u32> {
        match op {
            0x4E71 => Ok(exec_nop()),
            0x4E75 => exec_rts(&mut self.regs, bus),
            0x4E73 => exec_rte(&mut self.regs, bus),
            0x4E77 => exec_rtr(&mut self.regs, bus),
            0x4E76 => exec_trapv(&mut self.regs, bus),
            0x4E70 => Ok(132), // RESET: pulses the external reset line only
            _ if op & 0xFFF8 == 0x4E58 => exec_unlk(op, &mut self.regs, bus),
            _ if op & 0xFFF8 == 0x4E50 => exec_link(op, &mut self.regs, bus),
            _ if op & 0xFFF8 == 0x4880 => exec_ext(op, &mut self.regs),
            _ if op & 0xFFF8 == 0x48C0 => exec_ext(op, &mut self.regs),
            _ if op & 0xFFF8 == 0x4840 && ((op>>3)&7) == 0 => exec_swap(op, &mut self.regs),
            _ if op & 0xFFC0 == 0x4E80 => exec_jsr(op, &mut self.regs, bus),
            _ if op & 0xFFC0 == 0x4EC0 => exec_jmp(op, &mut self.regs, bus),
            _ if op & 0xFFC0 == 0x4840 => exec_pea(op, &mut self.regs, bus),
            _ if op & 0xFB80 == 0x4880 => exec_movem(op, &mut self.regs, bus),
            _ if op & 0xF1C0 == 0x4180 => exec_chk(op, &mut self.regs, bus),
            _ if op & 0xF1C0 == 0x41C0 => exec_lea(op, &mut self.regs, bus),
            _ if op & 0xFFC0 == 0x4800 => exec_nbcd(op, &mut self.regs, bus),
            _ if op & 0xFFC0 == 0x4AC0 => exec_tas(op, &mut self.regs, bus),
            _ if op & 0xFF00 == 0x4A00 => {
                let sz = decode_size(((op >> 6) & 3) as u8)?;
                exec_tst(op, sz, &mut self.regs, bus)
            }
            _ if op & 0xFF00 == 0x4200 => {
                let sz = decode_size(((op >> 6) & 3) as u8)?;
                exec_clr(op, sz, &mut self.regs, bus)
            }
            _ if op & 0xFFC0 == 0x44C0 => exec_move_to_ccr(op, &mut self.regs, bus), // MOVE to CCR
            _ if op & 0xFFC0 == 0x46C0 => exec_move_to_sr(op, &mut self.regs, bus),  // MOVE to SR
            _ if op & 0xFE00 == 0x4000 && (op >> 6) & 3 != 3 && (op & 0x0600 == 0x0000 || op & 0x0600 == 0x0200) => {
                // NEGX = 0x4000, NEG = 0x4400 — distinguish by bits [10:9]
                let negx = (op & 0x0C00) == 0x0000;
                let sz = decode_size(((op >> 6) & 3) as u8)?;
                if negx { exec_negx(op, sz, &mut self.regs, bus) }
                else    { exec_neg(op, sz, &mut self.regs, bus) }
            }
            _ if op & 0xFF00 == 0x4400 => {
                let sz = decode_size(((op >> 6) & 3) as u8)?;
                exec_neg(op, sz, &mut self.regs, bus)
            }
            _ if op & 0xFF00 == 0x4600 => {
                let sz = decode_size(((op >> 6) & 3) as u8)?;
                exec_not(op, sz, &mut self.regs, bus)
            }
            _ if op & 0xFFC0 == 0x40C0 => exec_move_from_sr(op, &mut self.regs, bus), // MOVE from SR
            _ if op & 0xFFF0 == 0x4E60 => exec_move_usp(op, &mut self.regs),            // MOVE USP
            _ if op == 0x4E72 => exec_stop(&mut self.regs, bus),
            _ if op & 0xFFF0 == 0x4E40 => exec_trap(op, &mut self.regs, bus), // TRAP #n
            _ => Err(GenesisError::Cpu(format!("Group4 unimplemented: ${op:04X} at ${:06X}", self.regs.pc - 2))),
        }
    }
}


fn decode_size(sz: u8) -> Result<Size> {
    match sz {
        0 => Ok(Size::Byte),
        1 => Ok(Size::Word),
        2 => Ok(Size::Long),
        _ => Err(GenesisError::Cpu(format!("Invalid size code {sz}"))),
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{registers::StatusRegister, system_bus::SystemBus};
    use genesis_core::rom::Rom;

    /// Build a minimal ROM with the given instruction bytes at the reset PC
    fn make_cpu_with_code(code: &[u8]) -> (Cpu, SystemBus) {
        let mut raw = vec![0u8; 0x10000];
        // Vectors: SSP=0xFF8000, PC=0x000100
        raw[0x00..0x04].copy_from_slice(&0x00FF_8000u32.to_be_bytes());
        raw[0x04..0x08].copy_from_slice(&0x0000_0100u32.to_be_bytes());
        // Header at 0x100
        raw[0x100..0x110].copy_from_slice(b"SEGA MEGA DRIVE ");
        raw[0x1A0..0x1A4].copy_from_slice(&0u32.to_be_bytes());
        raw[0x1A4..0x1A8].copy_from_slice(&0xFFFFu32.to_be_bytes());
        // Code at 0x100 (overlaps header — fine for tests)
        // actually put code at 0x200 to avoid header overlap
        raw[0x04..0x08].copy_from_slice(&0x0000_0200u32.to_be_bytes());
        raw[0x200..0x200 + code.len()].copy_from_slice(code);
        let rom = Rom::load(&raw).unwrap();
        let mut bus = SystemBus::new(rom);
        let cpu = Cpu::new(&mut bus).unwrap();
        (cpu, bus)
    }

    #[test]
    fn reset_vectors_loaded() {
        let (cpu, _) = make_cpu_with_code(&[]);
        assert_eq!(cpu.regs.pc,  0x200);
        assert_eq!(cpu.regs.ssp, 0x00FF_8000);
    }

    #[test]
    fn nop_executes() {
        let (mut cpu, mut bus) = make_cpu_with_code(&[0x4E, 0x71]); // NOP
        let cycles = cpu.step(&mut bus).unwrap();
        assert_eq!(cycles, 4);
        assert_eq!(cpu.regs.pc, 0x202);
    }

    #[test]
    fn moveq_sets_register() {
        // MOVEQ #42, D3 → 0x7642 (bit pattern: 0111 011 0 0010 1010)
        let (mut cpu, mut bus) = make_cpu_with_code(&[0x76, 0x2A]);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.regs.d[3], 42);
        assert!(!cpu.regs.sr.contains(StatusRegister::N));
        assert!(!cpu.regs.sr.contains(StatusRegister::Z));
    }

    #[test]
    fn moveq_zero_sets_z_flag() {
        let (mut cpu, mut bus) = make_cpu_with_code(&[0x70, 0x00]); // MOVEQ #0, D0
        cpu.step(&mut bus).unwrap();
        assert!(cpu.regs.sr.contains(StatusRegister::Z));
        assert!(!cpu.regs.sr.contains(StatusRegister::N));
    }

    #[test]
    fn moveq_negative_sets_n_flag() {
        let (mut cpu, mut bus) = make_cpu_with_code(&[0x70, 0xFF]); // MOVEQ #-1, D0
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.regs.d[0], 0xFFFF_FFFF);
        assert!(cpu.regs.sr.contains(StatusRegister::N));
    }

    #[test]
    fn move_w_dn_dn() {
        // MOVEQ #5, D1; MOVE.W D1, D2
        let code = [
            0x72, 0x05, // MOVEQ #5, D1
            0x34, 0x01, // MOVE.W D1, D2
        ];
        let (mut cpu, mut bus) = make_cpu_with_code(&code);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.regs.d[2] & 0xFFFF, 5);
    }

    #[test]
    fn add_dn_dn() {
        // MOVEQ #3, D0; MOVEQ #4, D1; ADD.L D1, D0
        let code = [
            0x70, 0x03, // MOVEQ #3, D0
            0x72, 0x04, // MOVEQ #4, D1
            0xD0, 0x81, // ADD.L D1, D0
        ];
        let (mut cpu, mut bus) = make_cpu_with_code(&code);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.regs.d[0], 7);
    }

    #[test]
    fn sub_sets_flags() {
        // MOVEQ #5, D0; MOVEQ #5, D1; SUB.L D1, D0 → result=0, Z set
        let code = [
            0x70, 0x05, // MOVEQ #5, D0
            0x72, 0x05, // MOVEQ #5, D1
            0x90, 0x81, // SUB.L D1, D0
        ];
        let (mut cpu, mut bus) = make_cpu_with_code(&code);
        for _ in 0..3 { cpu.step(&mut bus).unwrap(); }
        assert_eq!(cpu.regs.d[0], 0);
        assert!(cpu.regs.sr.contains(StatusRegister::Z));
    }

    #[test]
    fn clr_l_register() {
        // MOVEQ #$7F, D2; CLR.L D2
        let code = [
            0x74, 0x7F, // MOVEQ #127, D2
            0x42, 0x82, // CLR.L D2
        ];
        let (mut cpu, mut bus) = make_cpu_with_code(&code);
        for _ in 0..2 { cpu.step(&mut bus).unwrap(); }
        assert_eq!(cpu.regs.d[2], 0);
        assert!(cpu.regs.sr.contains(StatusRegister::Z));
    }

    #[test]
    fn and_masks_bits() {
        // MOVEQ #$FF, D0; ANDI.B #$0F, D0 → D0 = 0x0F
        let code = [
            0x70, 0xFF, // MOVEQ #-1 (0xFF sign-ext to 0xFFFFFFFF)
            0x02, 0x00, 0x00, 0x0F, // ANDI.B #$0F, D0
        ];
        let (mut cpu, mut bus) = make_cpu_with_code(&code);
        for _ in 0..2 { cpu.step(&mut bus).unwrap(); }
        assert_eq!(cpu.regs.d[0] & 0xFF, 0x0F);
    }

    #[test]
    fn bra_taken() {
        // BRA +4 (skip 4 bytes); two NOPs; NOP at +6
        let code = [
            0x60, 0x04,       // BRA +4 → jumps to offset 6 from here
            0x4E, 0x71,       // NOP (skipped)
            0x4E, 0x71,       // NOP (skipped)
            0x4E, 0x71,       // NOP (landed here)
        ];
        let (mut cpu, mut bus) = make_cpu_with_code(&code);
        let pc_before = cpu.regs.pc;
        cpu.step(&mut bus).unwrap(); // BRA
        assert_eq!(cpu.regs.pc, pc_before + 6);
    }

    #[test]
    fn bne_not_taken_when_zero() {
        // MOVEQ #0, D0 sets Z; BNE +4 should NOT branch
        let code = [
            0x70, 0x00, // MOVEQ #0, D0  → Z=1
            0x66, 0x04, // BNE +4        → not taken
            0x4E, 0x71, // NOP           → should execute
        ];
        let (mut cpu, mut bus) = make_cpu_with_code(&code);
        cpu.step(&mut bus).unwrap();
        let pc_after_bne_instr = cpu.regs.pc + 2; // after BNE
        cpu.step(&mut bus).unwrap(); // BNE
        // not taken: PC should be just after BNE
        assert_eq!(cpu.regs.pc, pc_after_bne_instr);
    }

    #[test]
    fn jsr_rts_roundtrip() {
        // JSR to a NOP+RTS, then check we return correctly
        //
        // 0x200: JSR 0x20A       (6 bytes: 0x4EB9 + 4-byte addr)
        // 0x206: MOVEQ #1, D7   (2 bytes: marker)
        // 0x208: NOP             (2 bytes: padding)
        // 0x20A: NOP             (subroutine body)
        // 0x20C: RTS
        let code = [
            0x4E, 0xB9, 0x00, 0x00, 0x02, 0x0A, // JSR $20A
            0x7E, 0x01,                           // MOVEQ #1, D7  ← return here
            0x4E, 0x71,                           // NOP
            0x4E, 0x71,                           // NOP (subroutine)
            0x4E, 0x75,                           // RTS
        ];
        let (mut cpu, mut bus) = make_cpu_with_code(&code);
        cpu.step(&mut bus).unwrap(); // JSR
        assert_eq!(cpu.regs.pc, 0x20A);
        cpu.step(&mut bus).unwrap(); // NOP in subroutine
        cpu.step(&mut bus).unwrap(); // RTS
        assert_eq!(cpu.regs.pc, 0x206); // returned correctly
        cpu.step(&mut bus).unwrap(); // MOVEQ #1, D7
        assert_eq!(cpu.regs.d[7], 1);
    }

    #[test]
    fn lsl_shifts_left() {
        // MOVEQ #1, D0; LSL.L #4, D0 → D0 = 16
        let code = [
            0x70, 0x01, // MOVEQ #1, D0
            0xE9, 0x88, // LSL.L #4, D0
        ];
        let (mut cpu, mut bus) = make_cpu_with_code(&code);
        for _ in 0..2 { cpu.step(&mut bus).unwrap(); }
        assert_eq!(cpu.regs.d[0], 16);
    }

    #[test]
    fn interrupt_taken_above_mask() {
        let (mut cpu, mut bus) = make_cpu_with_code(&[0x4E, 0x71]); // NOP loop
        cpu.regs.sr.set_interrupt_mask(3);
        cpu.interrupt(5); // level 5 > mask 3 → should be taken
        let cycles = cpu.step(&mut bus).unwrap();
        assert_eq!(cycles, 44); // interrupt cycles
    }

    #[test]
    fn interrupt_masked() {
        let (mut cpu, mut bus) = make_cpu_with_code(&[0x4E, 0x71]); // NOP
        cpu.regs.sr.set_interrupt_mask(6);
        cpu.interrupt(5); // level 5 ≤ mask 6 → should NOT be taken
        let cycles = cpu.step(&mut bus).unwrap();
        assert_eq!(cycles, 4); // NOP cycles, not interrupt
    }

    #[test]
    fn ext_w_sign_extends_byte() {
        // MOVEQ #-1, D0 → 0xFFFFFFFF; EXT.W D0 → 0xFFFFFFFF (byte -1 → word -1)
        let code = [
            0x70, 0xFF, // MOVEQ #-1, D0
            0x48, 0x80, // EXT.W D0
        ];
        let (mut cpu, mut bus) = make_cpu_with_code(&code);
        for _ in 0..2 { cpu.step(&mut bus).unwrap(); }
        assert_eq!(cpu.regs.d[0] & 0xFFFF, 0xFFFF);
    }

    #[test]
    fn line_a_and_line_f_trap_with_instruction_address() {
        for (op, vector) in [(0xA0u8, 10u32), (0xF0, 11)] {
            let (mut cpu, mut bus) = make_cpu_with_code(&[op, 0x00]);
            bus.rom.data[(vector * 4 + 2) as usize] = 0x03; // handler = $000300
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.regs.pc, 0x300);
            let sp = cpu.regs.read_an(7);
            assert_eq!(bus.read_long(sp + 2).unwrap(), 0x200, "stacked PC");
        }
    }

    #[test]
    fn tas_on_genesis_ram_sets_flags_but_does_not_write() {
        // TAS $FF0000
        let (mut cpu, mut bus) = make_cpu_with_code(&[0x4A, 0xF9, 0x00, 0xFF, 0x00, 0x00]);
        cpu.step(&mut bus).unwrap();
        assert!(cpu.regs.sr.contains(StatusRegister::Z));
        assert_eq!(bus.read_byte(0xFF0000).unwrap(), 0);
    }

    /// A CPU whose code is in RAM and whose stack is at 0xFF8000.
    fn cpu_in_ram(code: &[u16]) -> (Cpu, SystemBus) {
        let (mut cpu, mut bus) = make_cpu_with_code(&[0x4E, 0x71]);
        for (i, &word) in code.iter().enumerate() {
            bus.write_word(0xFF0000 + i as u32 * 2, word).unwrap();
        }
        cpu.regs.pc = 0xFF0000;
        cpu.regs.write_an(7, 0xFF8000);
        (cpu, bus)
    }

    #[test]
    fn divu_by_zero_traps() {
        let (mut cpu, mut bus) = cpu_in_ram(&[0x80FC, 0x0000]); // DIVU #0,D0
        cpu.regs.d[0] = 0x8000_1234;
        cpu.regs.sr = StatusRegister::from_bits_truncate(0x271F);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.regs.d[0], 0x8000_1234);
        assert_eq!(cpu.regs.read_an(7), 0xFF7FFA);
        assert_eq!(bus.read_word(0xFF7FFA).unwrap(), 0x2710, "only X is kept");
        assert_eq!(bus.read_long(0xFF7FFC).unwrap(), 0xFF0004, "returns after the DIVU");
    }

    #[test]
    fn exceptions_end_tracing_and_restore_it() {
        let (mut cpu, mut bus) = cpu_in_ram(&[0x4E40]); // TRAP #0
        cpu.regs.sr = StatusRegister::from_bits_truncate(0xA700);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.regs.sr.bits(), 0x2700);
        assert_eq!(bus.read_word(0xFF7FFA).unwrap(), 0xA700);
    }

    #[test]
    fn faulting_move_leaves_its_address_register() {
        // MOVE.L D0,(A0)+ and MOVE.L D0,-(A0) at an odd address.
        for (op, a0) in [(0x20C0, 0xFF1001), (0x2100, 0xFF0FFF)] {
            let (mut cpu, mut bus) = cpu_in_ram(&[op]);
            cpu.regs.write_an(0, 0xFF1001);
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.regs.read_an(0), a0);
            assert_eq!(bus.read_long(0xFF7FF4).unwrap(), a0, "stacked fault address");
        }
    }
}
