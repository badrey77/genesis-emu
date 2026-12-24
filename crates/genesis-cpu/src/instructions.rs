//! M68000 instruction execution.
//!
//! Each function takes the decoded opword, current registers, and bus,
//! and returns the number of cycles consumed.
//!
//! The CPU fetch/decode loop in cpu.rs calls into these.

use genesis_core::{bus::Bus, error::{GenesisError, Result}};
use crate::{
    addressing::{lea_cycles, resolve_ea, read_ea, write_ea, ResolvedEa, Size},
    registers::{Registers, StatusRegister},
};

// ── Flag helpers ──────────────────────────────────────────────────────────────

/// Update N and Z flags from a result value of given size
pub fn update_nz(sr: &mut StatusRegister, val: u32, size: Size) {
    let negative = match size {
        Size::Byte => val & 0x80 != 0,
        Size::Word => val & 0x8000 != 0,
        Size::Long => val & 0x8000_0000 != 0,
    };
    sr.set(StatusRegister::N, negative);
    sr.set(StatusRegister::Z, (val & size.mask()) == 0);
}

/// Full CCR update after addition: result = src + dst (+ carry_in)
pub fn update_flags_add(sr: &mut StatusRegister, src: u32, dst: u32, result: u32, size: Size) {
    let msb = match size {
        Size::Byte => 0x80,
        Size::Word => 0x8000,
        Size::Long => 0x8000_0000,
    };
    // Carry: use the unmasked sum. For Long, result is already u32 so we need
    // checked_add on the masked operands to detect overflow past size.mask().
    let carry = match size {
        Size::Long => (src as u64) + (dst as u64) > 0xFFFF_FFFF,
        _ => result > size.mask(),
    };
    let overflow = (!(src ^ dst) & (src ^ result)) & msb != 0;
    sr.set(StatusRegister::C, carry);
    sr.set(StatusRegister::X, carry);
    sr.set(StatusRegister::V, overflow);
    update_nz(sr, result & size.mask(), size);
}

/// Full CCR update after subtraction: result = dst - src
pub fn update_flags_sub(sr: &mut StatusRegister, src: u32, dst: u32, result: u32, size: Size) {
    let msb = match size {
        Size::Byte => 0x80u32,
        Size::Word => 0x8000,
        Size::Long => 0x8000_0000,
    };
    // Borrow: if src > dst (unsigned, using full precision for Long)
    let borrow = match size {
        Size::Long => src > dst,
        _ => (src & size.mask()) > (dst & size.mask()),
    };
    let overflow = ((src ^ dst) & (dst ^ result)) & msb != 0;
    sr.set(StatusRegister::C, borrow);
    sr.set(StatusRegister::X, borrow);
    sr.set(StatusRegister::V, overflow);
    update_nz(sr, result & size.mask(), size);
}

/// CCR update for CMP/CMPA — same as sub but X flag is NOT modified
pub fn update_flags_cmp(sr: &mut StatusRegister, src: u32, dst: u32, result: u32, size: Size) {
    let msb = match size {
        Size::Byte => 0x80u32,
        Size::Word => 0x8000,
        Size::Long => 0x8000_0000,
    };
    let borrow = match size {
        Size::Long => src > dst,
        _ => (src & size.mask()) > (dst & size.mask()),
    };
    let overflow = ((src ^ dst) & (dst ^ result)) & msb != 0;
    sr.set(StatusRegister::C, borrow);
    // X is NOT updated by CMP
    sr.set(StatusRegister::V, overflow);
    update_nz(sr, result & size.mask(), size);
}

// ── Cycle counts ──────────────────────────────────────────────────────────────

/// Cycles to change an operand in place. `ec` is the time for its address.
fn modify_cycles(ea: ResolvedEa, size: Size, ec: u32) -> u32 {
    match (ea, size) {
        (ResolvedEa::Memory(_), Size::Long) => 12 + ec,
        (ResolvedEa::Memory(_), _)          => 8 + ec,
        (_, Size::Long)                     => 6,
        _                                   => 4,
    }
}

/// Cycles for a long operation from `ea` to a register. Without a memory read
/// to overlap with, the second half of the addition takes 2 more.
fn long_to_register_cycles(ea: ResolvedEa, ec: u32) -> u32 {
    if matches!(ea, ResolvedEa::Memory(_)) { 6 + ec } else { 8 + ec }
}

/// JMP takes as long as LEA plus the refill of the prefetch queue, part of
/// which overlaps with reading an extension word.
fn jmp_cycles(mode: u8, reg: u8) -> u32 {
    match (mode, reg) {
        (0b010, _) => 8,
        (0b111, 0b001) => 12,
        (0b110, _) | (0b111, 0b011) => 14,
        _ => 10,
    }
}

/// DIVU without the operand fetch, following the microcode bit by bit.
fn divu_cycles(mut dividend: u32, divisor: u32) -> u32 {
    if dividend >> 16 >= divisor { return 10; } // overflow found at once
    let divisor = divisor << 16;
    let mut half_cycles = 38;
    for _ in 0..15 {
        let top = dividend & 0x8000_0000 != 0;
        dividend <<= 1;
        if top {
            dividend = dividend.wrapping_sub(divisor);
        } else {
            half_cycles += 2;
            if dividend >= divisor {
                dividend -= divisor;
                half_cycles -= 1;
            }
        }
    }
    half_cycles * 2
}

/// DIVS without the operand fetch.
fn divs_cycles(dividend: i32, divisor: i32) -> u32 {
    let mut half_cycles = if dividend < 0 { 7 } else { 6 };
    let (abs_dividend, abs_divisor) = (dividend.unsigned_abs(), divisor.unsigned_abs());
    if abs_dividend >> 16 >= abs_divisor { return (half_cycles + 2) * 2; }
    half_cycles += 55;
    if divisor >= 0 {
        if dividend >= 0 { half_cycles -= 1; } else { half_cycles += 1; }
    }
    // One more for every 0 among the upper 15 bits of the quotient.
    let quotient = (abs_dividend / abs_divisor) as u16;
    half_cycles += (!quotient >> 1).count_ones();
    half_cycles * 2
}

// ── Instruction implementations ───────────────────────────────────────────────

/// MOVE — copy src EA to dst EA, set N/Z/V=0/C=0
pub fn exec_move(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let src_mode = ((op >> 3) & 7) as u8;
    let src_reg  = (op & 7) as u8;
    let dst_reg  = ((op >> 9) & 7) as u8;
    let dst_mode = ((op >> 6) & 7) as u8;

    let (src_ea, sc) = resolve_ea(src_mode, src_reg, size, regs, bus)?;
    let val = read_ea(src_ea, size, regs, bus)?;

    // M68000 updates CCR from source value BEFORE writing to destination
    regs.sr.remove(StatusRegister::V | StatusRegister::C);
    update_nz(&mut regs.sr, val, size);

    let (dst_ea, dc) = resolve_ea(dst_mode, dst_reg, size, regs, bus)?;
    let written = match dst_ea {
        // Predecrement stores the low word first.
        ResolvedEa::Memory(addr) if dst_mode == 0b100 && size == Size::Long => {
            write_ea(ResolvedEa::Memory(addr.wrapping_add(2)), Size::Word, val & 0xFFFF, regs, bus)
                .and_then(|()| write_ea(dst_ea, Size::Word, val >> 16, regs, bus))
        }
        _ => write_ea(dst_ea, size, val, regs, bus),
    };
    if written.is_err() { move_write_fault(op, size, dst_ea, regs); }
    written?;

    // The decrement is hidden behind the prefetch.
    let dc = if dst_mode == 0b100 { dc - 2 } else { dc };
    Ok(4 + sc + dc)
}

/// Leave the registers as the 68000 does when the write of a MOVE faults. The
/// caller stacks PC - 2.
#[cold]
fn move_write_fault(op: u16, size: Size, dst_ea: ResolvedEa, regs: &mut Registers) {
    let ResolvedEa::Memory(addr) = dst_ea else { return };
    let dst_reg = ((op >> 9) & 7) as usize;
    let src_is_memory = op & 0x3F >= 0x10 && op & 0x3F != 0x3C;
    match (op >> 6) & 7 {
        // The increment comes after the write.
        0b011 => regs.write_an(dst_reg, addr),
        // The next word was prefetched before the write, and only the first
        // half of a long decrement has been done.
        0b100 => {
            regs.pc = regs.pc.wrapping_add(2);
            if size == Size::Long { regs.write_an(dst_reg, addr.wrapping_add(2)); }
        }
        // (xxx).L: after a memory source its last word is fetched after the write.
        0b111 if dst_reg == 1 && src_is_memory => regs.pc = regs.pc.wrapping_sub(2),
        _ => {}
    }
}

/// MOVEQ — move sign-extended 8-bit immediate to Dn
pub fn exec_moveq(op: u16, regs: &mut Registers) -> Result<u32> {
    let dn  = ((op >> 9) & 7) as usize;
    let imm = (op & 0xFF) as i8 as i32 as u32;
    regs.d[dn] = imm;
    regs.sr.remove(StatusRegister::V | StatusRegister::C);
    update_nz(&mut regs.sr, imm, Size::Long);
    Ok(4)
}

/// MOVEA — move to address register (no flags)
pub fn exec_movea(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let src_mode = ((op >> 3) & 7) as u8;
    let src_reg  = (op & 7) as u8;
    let dst_an   = ((op >> 9) & 7) as usize;

    let (src_ea, sc) = resolve_ea(src_mode, src_reg, size, regs, bus)?;
    let val = read_ea(src_ea, size, regs, bus)?;
    // Sign-extend word to long
    let val = if size == Size::Word { (val as i16) as i32 as u32 } else { val };
    regs.write_an(dst_an, val);
    Ok(4 + sc)
}

/// ADD/SUB/AND/OR/EOR — two-operand ALU
pub fn exec_alu(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let dn       = ((op >> 9) & 7) as usize;
    let ea_mode  = ((op >> 3) & 7) as u8;
    let ea_reg   = (op & 7) as u8;
    let dir      = (op >> 8) & 1; // 0 = EA→Dn, 1 = Dn→EA

    let group    = op >> 12;

    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;

    let (src, dst, target) = if dir == 0 {
        (read_ea(ea, size, regs, bus)?, regs.d[dn] & size.mask(), "dn")
    } else {
        (regs.d[dn] & size.mask(), read_ea(ea, size, regs, bus)?, "ea")
    };

    let result = match group {
        0xD => { // ADD
            let r = src.wrapping_add(dst);
            update_flags_add(&mut regs.sr, src, dst, r, size);
            r
        }
        0x9 => { // SUB
            let r = dst.wrapping_sub(src);
            update_flags_sub(&mut regs.sr, src, dst, r, size);
            r
        }
        0xC => { // AND
            let r = src & dst;
            regs.sr.remove(StatusRegister::V | StatusRegister::C);
            update_nz(&mut regs.sr, r, size);
            r
        }
        0x8 => { // OR
            let r = src | dst;
            regs.sr.remove(StatusRegister::V | StatusRegister::C);
            update_nz(&mut regs.sr, r, size);
            r
        }
        0xB => { // EOR (always Dn→EA direction)
            let r = src ^ dst;
            regs.sr.remove(StatusRegister::V | StatusRegister::C);
            update_nz(&mut regs.sr, r, size);
            r
        }
        _ => return Err(GenesisError::Cpu(format!("exec_alu: bad group {group:#X}"))),
    };

    if target == "dn" {
        let mask = size.mask();
        regs.d[dn] = (regs.d[dn] & !mask) | (result & mask);
    } else {
        write_ea(ea, size, result, regs, bus)?;
    }

    Ok(match (dir, size) {
        (0, Size::Long) => long_to_register_cycles(ea, ec),
        (0, _) => 4 + ec,
        // EOR to a register
        (_, Size::Long) if !matches!(ea, ResolvedEa::Memory(_)) => 8,
        _ => modify_cycles(ea, size, ec),
    })
}

/// ADDA/SUBA — add/subtract EA to/from An (no flags)
pub fn exec_adda_suba(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let an      = ((op >> 9) & 7) as usize;
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let is_sub  = (op >> 12) == 0x9;

    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;
    let val = read_ea(ea, size, regs, bus)?;
    let val = if size == Size::Word { (val as i16) as i32 as u32 } else { val };

    let cur = regs.read_an(an);
    let result = if is_sub {
        cur.wrapping_sub(val)
    } else {
        cur.wrapping_add(val)
    };
    regs.write_an(an, result);
    Ok(if size == Size::Long { long_to_register_cycles(ea, ec) } else { 8 + ec })
}

/// ADDQ/SUBQ — add/subtract 3-bit immediate (1–8) to EA
pub fn exec_addq_subq(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let imm3    = ((op >> 9) & 7) as u32;
    let imm     = if imm3 == 0 { 8 } else { imm3 };
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let is_sub  = (op & 0x0100) != 0;

    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;

    // ADDQ/SUBQ to An does not affect flags, and always operates on full 32 bits
    if matches!(ea, ResolvedEa::AddrReg(_)) {
        let cur = read_ea(ea, Size::Long, regs, bus)?;
        let result = if is_sub { cur.wrapping_sub(imm) } else { cur.wrapping_add(imm) };
        write_ea(ea, Size::Long, result, regs, bus)?;
        return Ok(8);
    }

    let dst = read_ea(ea, size, regs, bus)?;
    let result = if is_sub {
        let r = dst.wrapping_sub(imm);
        update_flags_sub(&mut regs.sr, imm, dst, r, size);
        r
    } else {
        let r = dst.wrapping_add(imm);
        update_flags_add(&mut regs.sr, imm, dst, r, size);
        r
    };
    write_ea(ea, size, result, regs, bus)?;
    Ok(match (ea, size) {
        (ResolvedEa::DataReg(_), Size::Long) => 8,
        _ => modify_cycles(ea, size, ec),
    })
}

/// ADDI/SUBI/ANDI/ORI/EORI — ALU with full immediate
pub fn exec_imm_alu(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    // Read immediate from PC
    let imm = match size {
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

    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;
    let dst = read_ea(ea, size, regs, bus)?;

    let op_kind = (op >> 8) & 0xF;
    let result = match op_kind {
        0x6 => { let r = dst.wrapping_add(imm); update_flags_add(&mut regs.sr, imm, dst, r, size); r } // ADDI
        0x4 => { let r = dst.wrapping_sub(imm); update_flags_sub(&mut regs.sr, imm, dst, r, size); r } // SUBI
        0x2 => { let r = dst & imm; regs.sr.remove(StatusRegister::V|StatusRegister::C); update_nz(&mut regs.sr, r, size); r } // ANDI
        0x0 => { let r = dst | imm; regs.sr.remove(StatusRegister::V|StatusRegister::C); update_nz(&mut regs.sr, r, size); r } // ORI
        0xA => { let r = dst ^ imm; regs.sr.remove(StatusRegister::V|StatusRegister::C); update_nz(&mut regs.sr, r, size); r } // EORI
        0xC => { // CMPI — just set flags, don't write
            let r = dst.wrapping_sub(imm);
            update_flags_cmp(&mut regs.sr, imm, dst, r, size);
            return Ok(match (ea, size) {
                (ResolvedEa::Memory(_), Size::Long) => 12 + ec,
                (_, Size::Long) => 14,
                _ => 8 + ec,
            });
        }
        _ => return Err(GenesisError::Cpu(format!("exec_imm_alu: bad op {op:#06X}"))),
    };

    write_ea(ea, size, result, regs, bus)?;
    Ok(match (ea, size) {
        (ResolvedEa::Memory(_), Size::Long) => 20 + ec,
        (ResolvedEa::Memory(_), _) => 12 + ec,
        (_, Size::Long) => 16,
        _ => 8,
    })
}

/// CMP — compare EA with Dn (sets flags, no write)
pub fn exec_cmp(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let dn      = ((op >> 9) & 7) as usize;
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;

    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;
    let src = read_ea(ea, size, regs, bus)?;
    let dst = regs.d[dn] & size.mask();
    let result = dst.wrapping_sub(src);
    update_flags_cmp(&mut regs.sr, src, dst, result, size);
    Ok(if size == Size::Long { 6 + ec } else { 4 + ec })
}

/// CMPA — compare EA with An
pub fn exec_cmpa(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let an      = ((op >> 9) & 7) as usize;
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;

    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;
    let src = read_ea(ea, size, regs, bus)?;
    let src = if size == Size::Word { (src as i16) as i32 as u32 } else { src };
    let dst = regs.read_an(an);
    let result = dst.wrapping_sub(src);
    update_flags_cmp(&mut regs.sr, src, dst, result, Size::Long);
    Ok(6 + ec)
}

/// CLR — clear EA, set Z, clear N/V/C
pub fn exec_clr(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;
    // M68000 reads destination before writing 0 (bus cycle occurs, value discarded)
    let _ = read_ea(ea, size, regs, bus)?;
    write_ea(ea, size, 0, regs, bus)?;
    regs.sr.remove(StatusRegister::N | StatusRegister::V | StatusRegister::C);
    regs.sr.insert(StatusRegister::Z);
    Ok(modify_cycles(ea, size, ec))
}

/// TST — test EA, set N/Z, clear V/C
pub fn exec_tst(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;
    let val = read_ea(ea, size, regs, bus)?;
    regs.sr.remove(StatusRegister::V | StatusRegister::C);
    update_nz(&mut regs.sr, val, size);
    Ok(4 + ec)
}

/// NEG — negate EA (0 - EA)
pub fn exec_neg(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;
    let val = read_ea(ea, size, regs, bus)?;
    let result = 0u32.wrapping_sub(val);
    update_flags_sub(&mut regs.sr, val, 0, result, size);
    write_ea(ea, size, result, regs, bus)?;
    Ok(modify_cycles(ea, size, ec))
}

/// NOT — bitwise NOT of EA
pub fn exec_not(
    op: u16, size: Size,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;
    let val = read_ea(ea, size, regs, bus)?;
    let result = !val & size.mask();
    regs.sr.remove(StatusRegister::V | StatusRegister::C);
    update_nz(&mut regs.sr, result, size);
    write_ea(ea, size, result, regs, bus)?;
    Ok(modify_cycles(ea, size, ec))
}

/// EXT — sign-extend Dn
pub fn exec_ext(op: u16, regs: &mut Registers) -> Result<u32> {
    let dn     = (op & 7) as usize;
    let to_long = (op & 0x0040) != 0; // 0x48C0 = EXT.L, 0x4880 = EXT.W
    if to_long {
        let val = (regs.d[dn] as i16) as i32 as u32;
        regs.d[dn] = val;
        regs.sr.remove(StatusRegister::V | StatusRegister::C);
        update_nz(&mut regs.sr, val, Size::Long);
    } else {
        let val = (regs.d[dn] as i8) as i16 as u32;
        regs.d[dn] = (regs.d[dn] & 0xFFFF_0000) | (val & 0xFFFF);
        regs.sr.remove(StatusRegister::V | StatusRegister::C);
        update_nz(&mut regs.sr, val, Size::Word);
    }
    Ok(4)
}

/// SWAP — swap high and low words of Dn
pub fn exec_swap(op: u16, regs: &mut Registers) -> Result<u32> {
    let dn = (op & 7) as usize;
    regs.d[dn] = (regs.d[dn] >> 16) | (regs.d[dn] << 16);
    regs.sr.remove(StatusRegister::V | StatusRegister::C);
    update_nz(&mut regs.sr, regs.d[dn], Size::Long);
    Ok(4)
}

/// LEA — load effective address into An
pub fn exec_lea(
    op: u16,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let an      = ((op >> 9) & 7) as usize;
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, _) = resolve_ea(ea_mode, ea_reg, Size::Long, regs, bus)?;
    let addr = match ea {
        ResolvedEa::Memory(a) => a,
        _ => return Err(GenesisError::Cpu("LEA: non-memory EA".into())),
    };
    regs.write_an(an, addr);
    Ok(lea_cycles(ea_mode, ea_reg))
}

/// PEA — push effective address onto stack
pub fn exec_pea(
    op: u16,
    regs: &mut Registers, bus: &mut impl Bus,
) -> Result<u32> {
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, _) = resolve_ea(ea_mode, ea_reg, Size::Long, regs, bus)?;
    let addr = match ea {
        ResolvedEa::Memory(a) => a,
        _ => return Err(GenesisError::Cpu("PEA: non-memory EA".into())),
    };
    let sp = regs.read_an(7).wrapping_sub(4);
    regs.write_an(7, sp);
    bus.write_long(sp, addr)?;
    Ok(8 + lea_cycles(ea_mode, ea_reg))
}

/// LINK — allocate stack frame
pub fn exec_link(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let an   = (op & 7) as usize;
    let disp = bus.read_word(regs.pc)? as i16 as i32;
    regs.pc  = regs.pc.wrapping_add(2);
    // Push An
    let sp = regs.read_an(7).wrapping_sub(4);
    regs.write_an(7, sp);
    bus.write_long(sp, regs.read_an(an))?;
    // Copy SP to An
    regs.write_an(an, sp);
    // Adjust SP by displacement
    let new_sp = (sp as i32).wrapping_add(disp) as u32;
    regs.write_an(7, new_sp);
    Ok(16)
}

/// UNLK — deallocate stack frame
pub fn exec_unlk(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let an = (op & 7) as usize;
    // SP ← An
    let sp = regs.read_an(an);
    regs.write_an(7, sp);
    // An ← (SP)  -- read from the address we just loaded into SP
    let val = bus.read_long(sp & 0x00FF_FFFF)?;
    regs.write_an(an, val);
    // SP ← SP + 4  -- but if An IS A7, this step is skipped because writing
    // An already updated A7; adding 4 would corrupt the result.
    // Real 68K: the +4 uses the address BEFORE the pop, so it only applies
    // when An != A7.
    if an != 7 {
        regs.write_an(7, sp.wrapping_add(4));
    }
    // If an == 7: after write_an(7, val) above, A7=val already. No +4.
    Ok(12)
}

/// Bcc/BRA/BSR — branch instructions
pub fn exec_branch(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let cond   = ((op >> 8) & 0xF) as u8;
    let disp8  = (op & 0xFF) as i8;
    let saved_pc = regs.pc;

    let (disp, instr_size) = if disp8 == 0 {
        let w = bus.read_word(regs.pc)? as i16 as i32;
        regs.pc = regs.pc.wrapping_add(2);
        (w, 4usize)
    } else {
        (disp8 as i32, 2usize)
    };

    let taken = match cond {
        0x0 => true,  // BRA
        0x1 => {      // BSR
            let ret = regs.pc;
            let sp  = regs.read_an(7).wrapping_sub(4);
            regs.write_an(7, sp);
            bus.write_long(sp, ret)?; // note: needs &mut; handled by caller cast
            regs.pc = (saved_pc as i32).wrapping_add(disp) as u32;
            return Ok(18);
        }
        0x2 => !regs.sr.contains(StatusRegister::C) && !regs.sr.contains(StatusRegister::Z), // HI
        0x3 =>  regs.sr.contains(StatusRegister::C) ||  regs.sr.contains(StatusRegister::Z),  // LS
        0x4 => !regs.sr.contains(StatusRegister::C), // CC
        0x5 =>  regs.sr.contains(StatusRegister::C), // CS
        0x6 => !regs.sr.contains(StatusRegister::Z), // NE
        0x7 =>  regs.sr.contains(StatusRegister::Z), // EQ
        0x8 => !regs.sr.contains(StatusRegister::V), // VC
        0x9 =>  regs.sr.contains(StatusRegister::V), // VS
        0xA => !regs.sr.contains(StatusRegister::N), // PL
        0xB =>  regs.sr.contains(StatusRegister::N), // MI
        0xC => regs.sr.contains(StatusRegister::N) == regs.sr.contains(StatusRegister::V), // GE
        0xD => regs.sr.contains(StatusRegister::N) != regs.sr.contains(StatusRegister::V), // LT
        0xE => !regs.sr.contains(StatusRegister::Z) &&
               (regs.sr.contains(StatusRegister::N) == regs.sr.contains(StatusRegister::V)), // GT
        0xF =>  regs.sr.contains(StatusRegister::Z) ||
               (regs.sr.contains(StatusRegister::N) != regs.sr.contains(StatusRegister::V)), // LE
        _ => false,
    };

    if taken {
        regs.pc = (saved_pc as i32).wrapping_add(disp) as u32;
        Ok(10)
    } else {
        Ok(if instr_size == 2 { 8 } else { 12 })
    }
}

/// DBcc — decrement and branch
pub fn exec_dbcc(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let cond = ((op >> 8) & 0xF) as u8;
    let dn   = (op & 7) as usize;
    let disp = bus.read_word(regs.pc)? as i16 as i32;
    let branch_target = regs.pc.wrapping_add(disp as u32);
    regs.pc  = regs.pc.wrapping_add(2);

    // DBcc: if condition FALSE, decrement Dn.W and branch if not -1
    let condition_true = match cond {
        0x0 => true,  // DBT — never branches (condition always true)
        0x1 => false, // DBF/DBRA — always tries to branch
        0x2 => !regs.sr.contains(StatusRegister::C) && !regs.sr.contains(StatusRegister::Z),
        0x3 =>  regs.sr.contains(StatusRegister::C) ||  regs.sr.contains(StatusRegister::Z),
        0x4 => !regs.sr.contains(StatusRegister::C),
        0x5 =>  regs.sr.contains(StatusRegister::C),
        0x6 => !regs.sr.contains(StatusRegister::Z),
        0x7 =>  regs.sr.contains(StatusRegister::Z),
        0x8 => !regs.sr.contains(StatusRegister::V),
        0x9 =>  regs.sr.contains(StatusRegister::V),
        0xA => !regs.sr.contains(StatusRegister::N),
        0xB =>  regs.sr.contains(StatusRegister::N),
        0xC => regs.sr.contains(StatusRegister::N) == regs.sr.contains(StatusRegister::V),
        0xD => regs.sr.contains(StatusRegister::N) != regs.sr.contains(StatusRegister::V),
        0xE => !regs.sr.contains(StatusRegister::Z) &&
               (regs.sr.contains(StatusRegister::N) == regs.sr.contains(StatusRegister::V)),
        0xF =>  regs.sr.contains(StatusRegister::Z) ||
               (regs.sr.contains(StatusRegister::N) != regs.sr.contains(StatusRegister::V)),
        _ => false,
    };

    if condition_true {
        return Ok(12); // condition true — no branch
    }

    // Decrement low word of Dn
    let count = (regs.d[dn] as u16).wrapping_sub(1);
    regs.d[dn] = (regs.d[dn] & 0xFFFF_0000) | count as u32;
    if count != 0xFFFF {
        regs.pc = branch_target;
        Ok(10)
    } else {
        Ok(14) // counter expired
    }
}

/// Scc — set byte if condition
pub fn exec_scc(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let cond    = ((op >> 8) & 0xF) as u8;
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, Size::Byte, regs, bus)?;

    let set = match cond {
        0x0 => true,
        0x1 => false,
        0x2 => !regs.sr.contains(StatusRegister::C) && !regs.sr.contains(StatusRegister::Z),
        0x3 =>  regs.sr.contains(StatusRegister::C) ||  regs.sr.contains(StatusRegister::Z),
        0x4 => !regs.sr.contains(StatusRegister::C),
        0x5 =>  regs.sr.contains(StatusRegister::C),
        0x6 => !regs.sr.contains(StatusRegister::Z),
        0x7 =>  regs.sr.contains(StatusRegister::Z),
        0x8 => !regs.sr.contains(StatusRegister::V),
        0x9 =>  regs.sr.contains(StatusRegister::V),
        0xA => !regs.sr.contains(StatusRegister::N),
        0xB =>  regs.sr.contains(StatusRegister::N),
        0xC => regs.sr.contains(StatusRegister::N) == regs.sr.contains(StatusRegister::V),
        0xD => regs.sr.contains(StatusRegister::N) != regs.sr.contains(StatusRegister::V),
        0xE => !regs.sr.contains(StatusRegister::Z) &&
               (regs.sr.contains(StatusRegister::N) == regs.sr.contains(StatusRegister::V)),
        0xF =>  regs.sr.contains(StatusRegister::Z) ||
               (regs.sr.contains(StatusRegister::N) != regs.sr.contains(StatusRegister::V)),
        _ => false,
    };

    write_ea(ea, Size::Byte, if set { 0xFF } else { 0x00 }, regs, bus)?;
    Ok(match ea {
        ResolvedEa::Memory(_) => 8 + ec,
        _ if set => 6,
        _ => 4,
    })
}

/// JMP — jump to EA
pub fn exec_jmp(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, _) = resolve_ea(ea_mode, ea_reg, Size::Long, regs, bus)?;
    regs.pc = match ea {
        ResolvedEa::Memory(a) => a,
        _ => return Err(GenesisError::Cpu("JMP: non-memory EA".into())),
    };
    Ok(jmp_cycles(ea_mode, ea_reg))
}

/// JSR — jump to subroutine
pub fn exec_jsr(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    // Resolve EA with real regs so PC advances past extension words BEFORE we push
    let (ea, _) = resolve_ea(ea_mode, ea_reg, Size::Long, regs, bus)?;
    let target = match ea {
        ResolvedEa::Memory(a) => a,
        _ => return Err(GenesisError::Cpu("JSR: non-memory EA".into())),
    };
    // On real M68000, if target is odd the address error fires during prefetch,
    // BEFORE the stack write is committed. Set PC so step() raises the fault from
    // the original (un-modified) SSP.
    if target & 1 != 0 {
        regs.pc = target;
        return Ok(jmp_cycles(ea_mode, ea_reg));
    }
    let ret_addr = regs.pc; // PC now points past the full instruction
    let sp = regs.read_an(7).wrapping_sub(4);
    regs.write_an(7, sp);
    bus.write_long(sp, ret_addr)?;
    regs.pc = target;
    Ok(8 + jmp_cycles(ea_mode, ea_reg))
}

/// RTS — return from subroutine
pub fn exec_rts(regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let sp = regs.read_an(7);
    regs.pc = bus.read_long(sp)?;
    regs.write_an(7, sp.wrapping_add(4));
    Ok(16)
}

/// RTE — return from exception (supervisor only)
pub fn exec_rte(regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    if !regs.is_supervisor() {
        return Err(GenesisError::Cpu("RTE in user mode".into()));
    }
    let sp  = regs.read_an(7);
    let sr  = bus.read_word(sp)?;
    let pc  = bus.read_long(sp + 2)?;
    regs.write_an(7, sp.wrapping_add(6));
    regs.sr = StatusRegister::from_bits_truncate(sr);
    regs.pc = pc;
    Ok(20)
}

/// RTR — restore CCR and return
pub fn exec_rtr(regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let sp  = regs.read_an(7);
    let ccr = bus.read_word(sp)? & 0x1F;
    let pc  = bus.read_long(sp + 2)?;
    regs.write_an(7, sp.wrapping_add(6));
    // Only update CCR bits (low byte of SR)
    let sr = (regs.sr.bits() & 0xFF00) | ccr;
    regs.sr = StatusRegister::from_bits_truncate(sr);
    regs.pc = pc;
    Ok(20)
}

/// NOP
pub fn exec_nop() -> u32 { 4 }

/// TRAP
pub fn exec_trap(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let vector = (op & 0xF) as u32;
    push_exception(regs, bus, 32 + vector)?;
    Ok(34)
}

/// TRAPV — trap if overflow set
pub fn exec_trapv(regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    if regs.sr.contains(StatusRegister::V) {
        push_exception(regs, bus, 7)?;
        Ok(34)
    } else {
        Ok(4)
    }
}

/// STOP — load SR immediate and halt until interrupt
pub fn exec_stop(regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    if !regs.is_supervisor() {
        return Err(GenesisError::Cpu("STOP in user mode".into()));
    }
    let imm = bus.read_word(regs.pc)?;
    regs.pc = regs.pc.wrapping_add(2);
    regs.sr = StatusRegister::from_bits_truncate(imm);
    // Signal to caller that CPU should halt until interrupt
    // We use a special error value that step() interprets as "halt"
    Err(GenesisError::Cpu("STOP".into()))
}

// ── BCD helpers ───────────────────────────────────────────────────────────────

/// Decimal add, `dst + src + x`, as the 68000's adder does it, including results
/// for invalid BCD digits. Returns (result, carry, overflow).
fn bcd_add(dst: u8, src: u8, x: bool) -> (u8, bool, bool) {
    let (d, s) = (dst as u16, src as u16);
    let sum = d + s + x as u16;
    let binary_carry  = ((s & d) | (!sum & s) | (!sum & d)) & 0x88;
    let decimal_carry = ((sum.wrapping_add(0x66) ^ sum) & 0x110) >> 1;
    let carries = binary_carry | decimal_carry;
    let result = sum.wrapping_add(carries - (carries >> 2));
    let carry    = (binary_carry | (sum & !result)) & 0x80 != 0;
    let overflow = (!sum & result) & 0x80 != 0;
    (result as u8, carry, overflow)
}

/// Decimal subtract, `dst - src - x`. Returns (result, borrow, overflow).
fn bcd_sub(dst: u8, src: u8, x: bool) -> (u8, bool, bool) {
    let diff = dst.wrapping_sub(src).wrapping_sub(x as u8);
    let borrows = ((!dst & src) | (diff & !dst) | (diff & src)) & 0x88;
    let result = diff.wrapping_sub(borrows - (borrows >> 2));
    let borrow   = (borrows | (!diff & result)) & 0x80 != 0;
    let overflow = (diff & !result) & 0x80 != 0;
    (result, borrow, overflow)
}

/// CCR update shared by the BCD instructions. Z is only ever cleared.
fn update_flags_bcd(sr: &mut StatusRegister, (result, carry, overflow): (u8, bool, bool)) {
    sr.set(StatusRegister::C, carry);
    sr.set(StatusRegister::X, carry);
    sr.set(StatusRegister::V, overflow);
    sr.set(StatusRegister::N, result & 0x80 != 0);
    if result != 0 { sr.remove(StatusRegister::Z); }
}

/// Pre-decrement An and read the operand (-(An) form of ADDX/SUBX/ABCD/SBCD).
/// Byte accesses through A7 move by 2 so the stack stays word-aligned.
fn read_predec(an: usize, size: Size, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let dec = if size == Size::Byte && an == 7 { 2 } else { size.bytes() };
    let start = regs.read_an(an);
    if size == Size::Long && start & 1 != 0 {
        // The low word is fetched first, so that is the access that faults.
        regs.write_an(an, start.wrapping_sub(2));
        return read_ea(ResolvedEa::Memory(start.wrapping_sub(2)), Size::Word, regs, bus);
    }
    let addr = start.wrapping_sub(dec);
    regs.write_an(an, addr);
    read_ea(ResolvedEa::Memory(addr), size, regs, bus)
}

// ── BCD instructions ──────────────────────────────────────────────────────────

/// ABCD — add decimal with extend: Dx + Dy + X (or -(Ax) + -(Ay) + X)
pub fn exec_abcd(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let rx = ((op >> 9) & 7) as usize;
    let ry = (op & 7) as usize;
    let mem = op & 8 != 0;
    let (src, dst) = if mem {
        let src = read_predec(ry, Size::Byte, regs, bus)?;
        (src as u8, read_predec(rx, Size::Byte, regs, bus)? as u8)
    } else {
        (regs.d[ry] as u8, regs.d[rx] as u8)
    };
    let res = bcd_add(dst, src, regs.sr.contains(StatusRegister::X));
    update_flags_bcd(&mut regs.sr, res);
    let dst_ea = if mem { ResolvedEa::Memory(regs.read_an(rx)) } else { ResolvedEa::DataReg(rx) };
    write_ea(dst_ea, Size::Byte, res.0 as u32, regs, bus)?;
    Ok(if mem { 18 } else { 6 })
}

/// SBCD — subtract decimal with extend: Dx − Dy − X (or -(Ax) − -(Ay) − X)
pub fn exec_sbcd(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let rx = ((op >> 9) & 7) as usize;
    let ry = (op & 7) as usize;
    let mem = op & 8 != 0;
    let (src, dst) = if mem {
        let src = read_predec(ry, Size::Byte, regs, bus)?;
        (src as u8, read_predec(rx, Size::Byte, regs, bus)? as u8)
    } else {
        (regs.d[ry] as u8, regs.d[rx] as u8)
    };
    let res = bcd_sub(dst, src, regs.sr.contains(StatusRegister::X));
    update_flags_bcd(&mut regs.sr, res);
    let dst_ea = if mem { ResolvedEa::Memory(regs.read_an(rx)) } else { ResolvedEa::DataReg(rx) };
    write_ea(dst_ea, Size::Byte, res.0 as u32, regs, bus)?;
    Ok(if mem { 18 } else { 6 })
}

/// NBCD — negate decimal with extend: 0 − Dn − X
pub fn exec_nbcd(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let mode = ((op >> 3) & 7) as u8;
    let reg  = (op & 7) as u8;
    let (ea, ea_cycles) = resolve_ea(mode, reg, Size::Byte, regs, bus)?;
    let dst = read_ea(ea, Size::Byte, regs, bus)? as u8;
    let res = bcd_sub(0, dst, regs.sr.contains(StatusRegister::X));
    update_flags_bcd(&mut regs.sr, res);
    write_ea(ea, Size::Byte, res.0 as u32, regs, bus)?;
    Ok(if matches!(ea, ResolvedEa::Memory(_)) { 8 + ea_cycles } else { 6 })
}

/// TAS — test a byte, then set its top bit
pub fn exec_tas(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let mode = ((op >> 3) & 7) as u8;
    let reg  = (op & 7) as u8;
    let (ea, ea_cycles) = resolve_ea(mode, reg, Size::Byte, regs, bus)?;
    let val = read_ea(ea, Size::Byte, regs, bus)? as u8;
    regs.sr.set(StatusRegister::N, val & 0x80 != 0);
    regs.sr.set(StatusRegister::Z, val == 0);
    regs.sr.remove(StatusRegister::V | StatusRegister::C);
    match ea {
        ResolvedEa::Memory(addr) => {
            bus.write_byte_tas(crate::addressing::mask24(addr), val | 0x80)?;
            Ok(10 + ea_cycles)
        }
        _ => {
            write_ea(ea, Size::Byte, (val | 0x80) as u32, regs, bus)?;
            Ok(4)
        }
    }
}

/// Instructions that raise a privilege violation in user mode.
pub fn is_privileged(op: u16) -> bool {
    matches!(op, 0x4E70 | 0x4E72 | 0x4E73 | 0x007C | 0x027C | 0x0A7C)
        || op & 0xFFF0 == 0x4E60 // MOVE USP
        || op & 0xFFC0 == 0x46C0 // MOVE to SR
}

/// CHK — check register against bounds; takes CHK exception (vector 6) if out of range.
/// M68000 supports CHK.W only: 0 ≤ Dn.W ≤ EA.W
pub fn exec_chk(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let dn   = ((op >> 9) & 7) as usize;
    let mode = ((op >> 3) & 7) as u8;
    let reg  = (op & 7) as u8;
    let (ea, ea_cycles) = resolve_ea(mode, reg, Size::Word, regs, bus)?;
    let bound = read_ea(ea, Size::Word, regs, bus)? as u16 as i16;
    let val   = (regs.d[dn] & 0xFFFF) as i16;
    // Z, V and C are officially undefined but always end up clear.
    regs.sr.remove(StatusRegister::Z | StatusRegister::V | StatusRegister::C);
    if val < 0 || val > bound {
        regs.sr.set(StatusRegister::N, val < 0);
        push_exception(regs, bus, 6)?;
        // The upper bound is tested first.
        return Ok(if val > bound { 38 } else { 40 } + ea_cycles);
    }
    Ok(10 + ea_cycles)
}

/// MULU — unsigned 16×16→32 multiply
pub fn exec_mulu(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let dn      = ((op >> 9) & 7) as usize;
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, Size::Word, regs, bus)?;
    let src = (read_ea(ea, Size::Word, regs, bus)? & 0xFFFF) as u32;
    let dst = (regs.d[dn] & 0xFFFF) as u32;
    let result = src * dst;
    regs.d[dn] = result;
    regs.sr.remove(StatusRegister::V | StatusRegister::C);
    update_nz(&mut regs.sr, result, Size::Long);
    Ok(38 + 2 * src.count_ones() + ec)
}

/// MULS — signed 16×16→32 multiply
pub fn exec_muls(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let dn      = ((op >> 9) & 7) as usize;
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, Size::Word, regs, bus)?;
    let src = (read_ea(ea, Size::Word, regs, bus)? as i16) as i32;
    let dst = (regs.d[dn] as i16) as i32;
    let result = (src * dst) as u32;
    regs.d[dn] = result;
    regs.sr.remove(StatusRegister::V | StatusRegister::C);
    update_nz(&mut regs.sr, result, Size::Long);
    // 2 cycles for every change between neighbouring bits of the multiplier.
    let changes = (src as u16 ^ (src << 1) as u16).count_ones();
    Ok(38 + 2 * changes + ec)
}

/// DIVU — unsigned 32/16 divide
pub fn exec_divu(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let dn      = ((op >> 9) & 7) as usize;
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, Size::Word, regs, bus)?;
    let divisor = read_ea(ea, Size::Word, regs, bus)? & 0xFFFF;
    if divisor == 0 {
        regs.sr.remove(StatusRegister::N | StatusRegister::Z | StatusRegister::V | StatusRegister::C);
        push_exception(regs, bus, 5)?; // divide-by-zero vector
        return Ok(38 + ec);
    }
    let dividend = regs.d[dn];
    let quotient  = dividend / divisor;
    let remainder = dividend % divisor;
    if quotient > 0xFFFF {
        // Overflow: V=1, C=0, N/Z/X unchanged
        regs.sr.insert(StatusRegister::V);
        regs.sr.remove(StatusRegister::C);
        return Ok(divu_cycles(dividend, divisor) + ec);
    }
    regs.d[dn] = (remainder << 16) | (quotient & 0xFFFF);
    // Normal: V=0, C=0, N/Z from quotient word, X not affected
    regs.sr.remove(StatusRegister::V | StatusRegister::C);
    update_nz(&mut regs.sr, quotient & 0xFFFF, Size::Word);
    Ok(divu_cycles(dividend, divisor) + ec)
}

/// ASL/ASR/LSL/LSR/ROL/ROR/ROXL/ROXR
pub fn exec_shift(op: u16, size: Size, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let kind     = ((op >> 3) & 0x3) << 3; // bits [4:3] of opword → 0,8,16,24
    let dir_left = (op & 0x0100) != 0;
    let count_reg= (op & 0x0020) != 0;
    let ea_sz    = (op >> 6) & 3;

    // Memory shift (ea_sz == 3): bits 10:9 encode shift type, bit 8 = direction
    if ea_sz == 3 {
        let kind_mem = ((op >> 9) & 0x3) << 3;
        let ea_mode = ((op >> 3) & 7) as u8;
        let ea_reg  = (op & 7) as u8;
        let (ea, ec) = resolve_ea(ea_mode, ea_reg, Size::Word, regs, bus)?;
        let val = read_ea(ea, Size::Word, regs, bus)?;
        let (result, cycles) = do_shift(kind_mem, dir_left, val, 1, Size::Word, &mut regs.sr);
        write_ea(ea, Size::Word, result, regs, bus)?;
        return Ok(8 + ec + cycles);
    }

    let count = if count_reg {
        (regs.d[((op >> 9) & 7) as usize] % 64) as u32
    } else {
        let c = (op >> 9) & 7;
        if c == 0 { 8 } else { c as u32 }
    };
    let dn = (op & 7) as usize;
    let val = regs.d[dn] & size.mask();
    let (result, shift_cycles) = do_shift(kind, dir_left, val, count, size, &mut regs.sr);
    let mask = size.mask();
    regs.d[dn] = (regs.d[dn] & !mask) | (result & mask);
    let base = if size == Size::Long { 8 } else { 6 };
    Ok(base + shift_cycles + count * 2)
}

fn do_shift(
    kind: u16, left: bool,
    val: u32, count: u32, size: Size,
    sr: &mut StatusRegister,
) -> (u32, u32) {
    let bits = size.bytes() as u32 * 8;
    let msb_mask = 1u32 << (bits - 1);
    let mask = size.mask();
    let x = sr.contains(StatusRegister::X);

    // Special cases for count == 0
    if count == 0 {
        if kind == 0x10 {
            // ROXL/ROXR count=0: C = X, N/Z updated, V=0
            let x = sr.contains(StatusRegister::X);
            sr.set(StatusRegister::C, x);
            sr.remove(StatusRegister::V);
        } else {
            // All other shifts count=0: C=0, V=0, X unchanged, N/Z updated
            sr.remove(StatusRegister::C | StatusRegister::V);
        }
        sr.set(StatusRegister::N, val & msb_mask != 0);
        sr.set(StatusRegister::Z, val & mask == 0);
        return (val & mask, 0);
    }

    // For ROL/ROR: use count mod bits (rotation is cyclic)
    // For other shifts: count > bits → special behavior
    if kind == 0x18 { // ROL/ROR — pure rotation
        let count = count % bits;
        let result = if count == 0 {
            val & mask
        } else if left {
            ((val << count) | (val >> (bits - count))) & mask
        } else {
            ((val >> count) | (val << (bits - count))) & mask
        };
        let c_out = if left { result & 1 != 0 } else { result & msb_mask != 0 };
        sr.set(StatusRegister::C, c_out);
        sr.remove(StatusRegister::V);
        sr.set(StatusRegister::N, result & msb_mask != 0);
        sr.set(StatusRegister::Z, result & mask == 0);
        // ROL/ROR: X NOT modified
        return (result, 0);
    }

    if kind == 0x10 { // ROXL/ROXR — rotate through X
        let count = count % (bits + 1); // modulo bits+1 for ROXL/ROXR
        // After modulo, count=0 means full rotation: C = X, result unchanged
        if count == 0 {
            sr.set(StatusRegister::C, x);
            sr.remove(StatusRegister::V);
            sr.set(StatusRegister::N, val & msb_mask != 0);
            sr.set(StatusRegister::Z, val & mask == 0);
            return (val & mask, 0);
        }
        let mut r = val & mask;
        let mut c_out = false;
        let mut xi = x;
        for _ in 0..count {
            if left {
                c_out = r & msb_mask != 0;
                r = ((r << 1) | if xi { 1 } else { 0 }) & mask;
            } else {
                c_out = r & 1 != 0;
                r = ((r >> 1) | if xi { msb_mask } else { 0 }) & mask;
            }
            xi = c_out;
        }
        sr.set(StatusRegister::C, c_out);
        sr.set(StatusRegister::X, c_out);
        sr.remove(StatusRegister::V);
        sr.set(StatusRegister::N, r & msb_mask != 0);
        sr.set(StatusRegister::Z, r & mask == 0);
        return (r, 0);
    }

    // ASL/ASR/LSL/LSR: handle count >= bits specially
    if count > bits {
        // count > size: result = 0 (LSR/LSL/ASL) or sign-fill (ASR)
        // C = X = 0 always
        let result = if kind == 0x00 && !left {
            // ASR: fill with sign
            if val & msb_mask != 0 { mask } else { 0 }
        } else {
            0
        };
        // ASL: V = 1 if any bit was nonzero (sign changed at some point)
        // LSR/LSL/ASR: V = 0
        let overflow = kind == 0x00 && left && (val & mask) != 0;
        sr.remove(StatusRegister::C | StatusRegister::X);
        sr.set(StatusRegister::V, overflow);
        sr.set(StatusRegister::N, result & msb_mask != 0);
        sr.set(StatusRegister::Z, result & mask == 0);
        return (result, 0);
    }

    if count == bits {
        // count == size: C = X = last bit that would be shifted out
        let c_bit = if left {
            // LSL/ASL: last bit out is original bit0
            val & 1 != 0
        } else {
            // LSR/ASR: last bit out is original MSB
            val & msb_mask != 0
        };
        let result = if kind == 0x00 && !left {
            // ASR: fill with sign
            if val & msb_mask != 0 { mask } else { 0 }
        } else if left {
            0
        } else {
            0
        };
        // ASL overflow: any bit shifted out differs from result sign
        // For count == bits, result = 0 (all bits shifted out), result_sign = 0
        // V = 1 if any bit of original value is nonzero
        let overflow = if kind == 0x00 && left {
            (val & mask) != 0
        } else {
            false
        };
        sr.set(StatusRegister::C, c_bit);
        sr.set(StatusRegister::X, c_bit);
        sr.set(StatusRegister::V, overflow);
        sr.set(StatusRegister::N, result & msb_mask != 0);
        sr.set(StatusRegister::Z, result & mask == 0);
        return (result, 0);
    }

    // Normal case: 0 < count < bits
    let (result, last_out, overflow) = match kind {
        0x00 => { // ASL/ASR
            if left {
                let r = (val << count) & mask;
                let out = (val >> (bits - count)) & 1 != 0;
                // V = set if sign bit changes at any time
                let result_sign = (r >> (bits - 1)) & 1;
                let ov = (0..count).any(|i| (val >> (bits - 1 - i)) & 1 != result_sign);
                (r, out, ov)
            } else {
                // ASR: sign-fill from left
                let shifted = val >> count;
                let sign_fill = if val & msb_mask != 0 { mask ^ (mask >> count) } else { 0 };
                let r = (shifted | sign_fill) & mask;
                let out = (val >> (count - 1)) & 1 != 0;
                (r, out, false)
            }
        }
        0x08 => { // LSL/LSR
            if left {
                let r = (val << count) & mask;
                let out = (val >> (bits - count)) & 1 != 0;
                (r, out, false)
            } else {
                let r = (val >> count) & mask;
                let out = (val >> (count - 1)) & 1 != 0;
                (r, out, false)
            }
        }
        _ => (val & mask, false, false),
    };

    sr.set(StatusRegister::C, last_out);
    sr.set(StatusRegister::X, last_out);
    sr.set(StatusRegister::V, overflow);
    sr.set(StatusRegister::N, result & msb_mask != 0);
    sr.set(StatusRegister::Z, result & mask == 0);

    (result, 0)
}


/// BTST/BSET/BCLR/BCHG — bit operations
pub fn exec_bit_op(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let kind     = (op >> 6) & 3; // 0=BTST 1=BCHG 2=BCLR 3=BSET
    let imm_bit  = (op & 0x0100) == 0; // bit# from next word vs Dn
    let ea_mode  = ((op >> 3) & 7) as u8;
    let ea_reg   = (op & 7) as u8;

    let is_reg = ea_mode == 0;
    let size   = if is_reg { Size::Long } else { Size::Byte };

    let bit_num = if imm_bit {
        let w = bus.read_word(regs.pc)?;
        regs.pc = regs.pc.wrapping_add(2);
        if is_reg { (w & 31) as u32 } else { (w & 7) as u32 }
    } else {
        let dn = ((op >> 9) & 7) as usize;
        if is_reg { regs.d[dn] % 32 } else { regs.d[dn] % 8 }
    };

    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;
    let val = read_ea(ea, size, regs, bus)?;
    let mask = 1u32 << bit_num;

    regs.sr.set(StatusRegister::Z, val & mask == 0);

    let result = match kind {
        0 => val,              // BTST — test only
        1 => val ^ mask,       // BCHG
        2 => val & !mask,      // BCLR
        3 => val | mask,       // BSET
        _ => unreachable!(),
    };

    if kind != 0 {
        write_ea(ea, size, result, regs, bus)?;
    }

    let fetch = if imm_bit { 4 } else { 0 };
    Ok(fetch + match (ea, kind) {
        (ResolvedEa::DataReg(_), 0) => 6,
        // Bits in the upper half take one more step.
        (ResolvedEa::DataReg(_), 2) => if bit_num < 16 { 8 } else { 10 },
        (ResolvedEa::DataReg(_), _) => if bit_num < 16 { 6 } else { 8 },
        (ResolvedEa::Immediate(_), _) => 6 + ec,
        (_, 0) => 4 + ec,
        _ => 8 + ec,
    })
}

/// MOVEM — move multiple registers to/from memory
pub fn exec_movem(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let dir     = (op & 0x0400) != 0; // 0=reg→mem, 1=mem→reg
    let size    = if op & 0x0040 != 0 { Size::Long } else { Size::Word };
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let mask    = bus.read_word(regs.pc)? as u32;
    regs.pc     = regs.pc.wrapping_add(2);

    let mut addr = match ea_mode {
        0b010 => regs.read_an(ea_reg as usize),
        0b011 => regs.read_an(ea_reg as usize), // (An)+
        0b100 => regs.read_an(ea_reg as usize), // -(An)
        0b101 => {
            let ext = bus.read_word(regs.pc)? as i16 as i32;
            regs.pc = regs.pc.wrapping_add(2);
            (regs.read_an(ea_reg as usize) as i32 + ext) as u32
        }
        0b110 => { // d8(An, Xn)
            let ext = bus.read_word(regs.pc)?;
            regs.pc = regs.pc.wrapping_add(2);
            let disp = (ext & 0xFF) as i8 as i32;
            let xn_reg = ((ext >> 12) & 7) as usize;
            let xn_long = ext & 0x0800 != 0;
            let xn_val = if ext & 0x8000 != 0 {
                if xn_long { regs.read_an(xn_reg) as i32 } else { (regs.read_an(xn_reg) as i16) as i32 }
            } else {
                if xn_long { regs.d[xn_reg] as i32 } else { (regs.d[xn_reg] as i16) as i32 }
            };
            ((regs.read_an(ea_reg as usize) as i32).wrapping_add(xn_val).wrapping_add(disp)) as u32
        }
        0b111 if ea_reg == 0 => {
            let a = bus.read_word(regs.pc)? as i16 as u32;
            regs.pc = regs.pc.wrapping_add(2);
            a
        }
        0b111 if ea_reg == 1 => {
            let a = bus.read_long(regs.pc)?;
            regs.pc = regs.pc.wrapping_add(4);
            a
        }
        0b111 if ea_reg == 2 => { // d16(PC)
            let base = regs.pc;
            let ext = bus.read_word(regs.pc)? as i16 as i32;
            regs.pc = regs.pc.wrapping_add(2);
            ((base as i32).wrapping_add(ext)) as u32
        }
        0b111 if ea_reg == 3 => { // d8(PC, Xn)
            let base = regs.pc;
            let ext = bus.read_word(regs.pc)?;
            regs.pc = regs.pc.wrapping_add(2);
            let disp = (ext & 0xFF) as i8 as i32;
            let xn_reg = ((ext >> 12) & 7) as usize;
            let xn_long = ext & 0x0800 != 0;
            let xn_val = if ext & 0x8000 != 0 {
                if xn_long { regs.read_an(xn_reg) as i32 } else { (regs.read_an(xn_reg) as i16) as i32 }
            } else {
                if xn_long { regs.d[xn_reg] as i32 } else { (regs.d[xn_reg] as i16) as i32 }
            };
            ((base as i32).wrapping_add(xn_val).wrapping_add(disp)) as u32
        }
        _ => return Err(GenesisError::Cpu(format!("MOVEM: bad EA mode {ea_mode}"))),
    };

    let mut count = 0u32;

    if !dir {
        // Register → Memory
        // Pre-decrement: mask bit *position* always matches the encoded bit (bit0..bit15
        // in program order); only the *register identity* for each bit is reversed
        // (bit0=A7..bit7=A0,bit8=D7..bit15=D0) instead of the normal (bit0=D0..bit15=A7).
        let is_predec = ea_mode == 0b100;
        for i in 0..16u32 {
            if mask & (1 << i) != 0 {
                let reg_bit = if is_predec { 15 - i } else { i };
                let val = if reg_bit < 8 { regs.d[reg_bit as usize] } else { regs.read_an((reg_bit - 8) as usize) };
                if is_predec { addr = addr.wrapping_sub(size.bytes()); }
                match size {
                    Size::Word => bus.write_word(addr, val as u16)?,
                    // Predecrement stores the low word first.
                    Size::Long if is_predec => {
                        bus.write_word(addr.wrapping_add(2), val as u16)?;
                        bus.write_word(addr, (val >> 16) as u16)?;
                    }
                    Size::Long => bus.write_long(addr, val)?,
                    _ => {}
                }
                if !is_predec { addr = addr.wrapping_add(size.bytes()); }
                count += 1;
            }
        }
        if is_predec { regs.write_an(ea_reg as usize, addr); }
    } else {
        // Memory → Register
        // The first read faults on an odd address, after one increment.
        if ea_mode == 0b011 && addr & 1 != 0 && mask != 0 {
            regs.write_an(ea_reg as usize, addr.wrapping_add(2));
        }
        for i in 0..16u32 {
            if mask & (1 << i) != 0 {
                let val = match size {
                    Size::Word => {
                        let w = bus.read_word(addr)? as i16 as i32 as u32;
                        addr = addr.wrapping_add(2);
                        w
                    }
                    Size::Long => {
                        let l = bus.read_long(addr)?;
                        addr = addr.wrapping_add(4);
                        l
                    }
                    _ => 0,
                };
                if i < 8 { regs.d[i as usize] = val; }
                else     { regs.write_an((i - 8) as usize, val); }
                count += 1;
            }
        }
        if ea_mode == 0b011 { regs.write_an(ea_reg as usize, addr); } // post-inc update
    }

    // Loading reads one word more than needed.
    let base = 4 + lea_cycles(ea_mode, ea_reg) + if dir { 4 } else { 0 };
    // Unlike LEA, the indexed modes take 2 more than an absolute long.
    let base = match (ea_mode, ea_reg) {
        (0b011 | 0b100, _) => if dir { 12 } else { 8 },
        (0b110, _) | (0b111, 0b011) => base - 2,
        _ => base,
    };
    Ok(base + count * size.bytes() * 2)
}

/// EXG — exchange two registers
pub fn exec_exg(op: u16, regs: &mut Registers) -> Result<u32> {
    let rx   = ((op >> 9) & 7) as usize;
    let ry   = (op & 7) as usize;
    let mode = (op >> 3) & 0x1F;
    match mode {
        0x08 => { regs.d.swap(rx, ry); }           // Dx ↔ Dy
        0x09 => {                                    // Ax ↔ Ay
            let tmp = regs.read_an(rx);
            regs.write_an(rx, regs.read_an(ry));
            regs.write_an(ry, tmp);
        }
        0x11 => {                                    // Dx ↔ Ay
            let tmp = regs.d[rx];
            regs.d[rx] = regs.read_an(ry);
            regs.write_an(ry, tmp);
        }
        _ => return Err(GenesisError::Cpu(format!("EXG: bad mode {mode:#X}"))),
    }
    Ok(6)
}

/// ORI/ANDI/EORI to CCR — modify only the low 5 bits of SR
pub fn exec_imm_to_ccr(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let imm = (bus.read_word(regs.pc)? & 0x1F) as u16;
    regs.pc = regs.pc.wrapping_add(2);
    let ccr = regs.sr.bits() & 0x1F;
    let result = match (op >> 8) & 0xF {
        0x0 => ccr | imm,              // ORI to CCR
        0x2 => ccr & imm,              // ANDI to CCR
        0xA => ccr ^ imm,              // EORI to CCR
        _ => return Err(GenesisError::Cpu(format!("imm_to_ccr bad op {op:#06X}"))),
    };
    let sr = (regs.sr.bits() & 0xFF00) | result;
    regs.sr = StatusRegister::from_bits_truncate(sr);
    Ok(20)
}

/// ORI/ANDI/EORI to SR — modify full SR (supervisor only)
pub fn exec_imm_to_sr(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    if !regs.is_supervisor() {
        return Err(GenesisError::Cpu("privileged instruction in user mode".into()));
    }
    let imm = bus.read_word(regs.pc)?;
    regs.pc = regs.pc.wrapping_add(2);
    let sr = regs.sr.bits();
    let result = match (op >> 8) & 0xF {
        0x0 => sr | imm,               // ORI to SR
        0x2 => sr & imm,               // ANDI to SR
        0xA => sr ^ imm,               // EORI to SR
        _ => return Err(GenesisError::Cpu(format!("imm_to_sr bad op {op:#06X}"))),
    };
    regs.sr = StatusRegister::from_bits_truncate(result);
    Ok(20)
}

/// MOVE to CCR — load EA word into CCR (low 5 bits of SR)
pub fn exec_move_to_ccr(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, Size::Word, regs, bus)?;
    let val = read_ea(ea, Size::Word, regs, bus)? & 0x1F;
    let sr = (regs.sr.bits() & 0xFF00) | val as u16;
    regs.sr = StatusRegister::from_bits_truncate(sr);
    Ok(12 + ec)
}

/// MOVE to SR — load EA word into full SR (supervisor only)
pub fn exec_move_to_sr(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    if !regs.is_supervisor() {
        return Err(GenesisError::Cpu("MOVE to SR: privileged".into()));
    }
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, Size::Word, regs, bus)?;
    let val = read_ea(ea, Size::Word, regs, bus)?;
    regs.sr = StatusRegister::from_bits_truncate(val as u16);
    Ok(12 + ec)
}

/// MOVE from SR — copy SR to destination EA
pub fn exec_move_from_sr(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let val = regs.sr.bits() as u32;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, Size::Word, regs, bus)?;
    // M68000 reads destination before writing (bus cycle, value discarded)
    let _ = read_ea(ea, Size::Word, regs, bus)?;
    write_ea(ea, Size::Word, val, regs, bus)?;
    Ok(if matches!(ea, ResolvedEa::Memory(_)) { 8 + ec } else { 6 })
}

/// MOVE USP — move between USP and An (supervisor only)
pub fn exec_move_usp(op: u16, regs: &mut Registers) -> Result<u32> {
    if !regs.is_supervisor() {
        return Err(GenesisError::Cpu("MOVE USP: privileged".into()));
    }
    let an  = (op & 7) as usize;
    let dir = (op >> 3) & 1; // 0 = An→USP, 1 = USP→An
    if dir == 0 {
        regs.usp = regs.read_an(an);
    } else {
        let usp = regs.usp;
        regs.write_an(an, usp);
    }
    Ok(4)
}

/// NEGX — negate with extend: result = 0 - dst - X
pub fn exec_negx(op: u16, size: Size, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, size, regs, bus)?;
    let dst = read_ea(ea, size, regs, bus)?;
    let x   = if regs.sr.contains(StatusRegister::X) { 1u32 } else { 0 };
    let result = 0u32.wrapping_sub(dst).wrapping_sub(x);
    // Flags: C/X set if borrow, V set if overflow, Z cleared only if result != 0
    let borrow = dst != 0 || x != 0;
    regs.sr.set(StatusRegister::C, borrow);
    regs.sr.set(StatusRegister::X, borrow);
    let msb = match size { Size::Byte => 0x80, Size::Word => 0x8000, Size::Long => 0x8000_0000 };
    let overflow = ((0u32 ^ dst) & (0u32 ^ result)) & msb != 0;
    regs.sr.set(StatusRegister::V, overflow);
    regs.sr.set(StatusRegister::N, result & msb != 0);
    // Z: cleared if result nonzero; left set if result zero (not forced set)
    if result & size.mask() != 0 { regs.sr.remove(StatusRegister::Z); }
    write_ea(ea, size, result, regs, bus)?;
    Ok(modify_cycles(ea, size, ec))
}

/// ADDX — add with extend: dst = dst + src + X
pub fn exec_addx(op: u16, size: Size, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let rx     = (op & 7) as usize;
    let ry     = ((op >> 9) & 7) as usize;
    let mem_op = (op & 0x0008) != 0; // 0=Dn+Dn, 1=-(An)+-(An)
    let x      = if regs.sr.contains(StatusRegister::X) { 1u32 } else { 0 };

    let (src, dst) = if mem_op {
        let s = read_predec(rx, size, regs, bus)?;
        let d = read_predec(ry, size, regs, bus)?;
        (s, d)
    } else {
        (regs.d[rx] & size.mask(), regs.d[ry] & size.mask())
    };

    let result = src.wrapping_add(dst).wrapping_add(x);
    let carry = src as u64 + dst as u64 + x as u64 > size.mask() as u64;
    let msb = match size { Size::Byte => 0x80, Size::Word => 0x8000, Size::Long => 0x8000_0000 };
    let overflow = (!(src ^ dst) & (src ^ result)) & msb != 0;
    regs.sr.set(StatusRegister::C, carry);
    regs.sr.set(StatusRegister::X, carry);
    regs.sr.set(StatusRegister::V, overflow);
    regs.sr.set(StatusRegister::N, result & msb != 0);
    if result & size.mask() != 0 { regs.sr.remove(StatusRegister::Z); }

    if mem_op {
        let dst_addr = regs.read_an(ry);
        write_ea(ResolvedEa::Memory(dst_addr), size, result, regs, bus)?;
    } else {
        let mask = size.mask();
        regs.d[ry] = (regs.d[ry] & !mask) | (result & mask);
    }
    Ok(match (mem_op, size) {
        (true, Size::Long) => 30,
        (true, _) => 18,
        (false, Size::Long) => 8,
        (false, _) => 4,
    })
}

/// SUBX — subtract with extend: dst = dst - src - X
pub fn exec_subx(op: u16, size: Size, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let rx     = (op & 7) as usize;
    let ry     = ((op >> 9) & 7) as usize;
    let mem_op = (op & 0x0008) != 0;
    let x      = if regs.sr.contains(StatusRegister::X) { 1u32 } else { 0 };

    let (src, dst) = if mem_op {
        let s = read_predec(rx, size, regs, bus)?;
        let d = read_predec(ry, size, regs, bus)?;
        (s, d)
    } else {
        (regs.d[rx] & size.mask(), regs.d[ry] & size.mask())
    };

    let result = dst.wrapping_sub(src).wrapping_sub(x);
    let borrow = src > dst || (x > 0 && src == dst);
    let msb = match size { Size::Byte => 0x80, Size::Word => 0x8000, Size::Long => 0x8000_0000 };
    let overflow = ((src ^ dst) & (dst ^ result)) & msb != 0;
    regs.sr.set(StatusRegister::C, borrow);
    regs.sr.set(StatusRegister::X, borrow);
    regs.sr.set(StatusRegister::V, overflow);
    regs.sr.set(StatusRegister::N, result & msb != 0);
    if result & size.mask() != 0 { regs.sr.remove(StatusRegister::Z); }

    if mem_op {
        let dst_addr = regs.read_an(ry);
        write_ea(ResolvedEa::Memory(dst_addr), size, result, regs, bus)?;
    } else {
        let mask = size.mask();
        regs.d[ry] = (regs.d[ry] & !mask) | (result & mask);
    }
    Ok(match (mem_op, size) {
        (true, Size::Long) => 30,
        (true, _) => 18,
        (false, Size::Long) => 8,
        (false, _) => 4,
    })
}

/// DIVS — signed 32/16 divide
pub fn exec_divs(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let dn      = ((op >> 9) & 7) as usize;
    let ea_mode = ((op >> 3) & 7) as u8;
    let ea_reg  = (op & 7) as u8;
    let (ea, ec) = resolve_ea(ea_mode, ea_reg, Size::Word, regs, bus)?;
    let divisor = read_ea(ea, Size::Word, regs, bus)? as i16 as i32;
    if divisor == 0 {
        push_exception(regs, bus, 5)?; // divide-by-zero
        return Ok(38 + ec);
    }
    let dividend = regs.d[dn] as i32;
    let quotient  = dividend.wrapping_div(divisor);
    let remainder = dividend.wrapping_rem(divisor);
    // The quotient of -2^31 / -1 wraps, but stays out of range.
    if quotient < -32768 || quotient > 32767 {
        // Overflow: V=1, C=0, N/Z/X unchanged
        regs.sr.insert(StatusRegister::V);
        regs.sr.remove(StatusRegister::C);
        return Ok(divs_cycles(dividend, divisor) + ec);
    }
    regs.d[dn] = ((remainder as u32 & 0xFFFF) << 16) | (quotient as u32 & 0xFFFF);
    // Normal: V=0, C=0, N/Z from quotient word, X not affected
    regs.sr.remove(StatusRegister::V | StatusRegister::C);
    update_nz(&mut regs.sr, quotient as u32 & 0xFFFF, Size::Word);
    Ok(divs_cycles(dividend, divisor) + ec)
}

/// Push exception frame and jump to vector
pub fn push_exception(regs: &mut Registers, bus: &mut impl Bus, vector: u32) -> Result<()> {
    push_exception_with_info(regs, bus, vector, 0, 0)
}

/// Push exception frame and jump to vector.
/// For address error (vectors 2, 3): also pushes access address and IR word.
/// Fault type for address/bus error frames — determines the special status word
#[derive(Debug, Clone, Copy)]
pub enum FaultType {
    /// Odd address on an instruction fetch (fetching from PC)
    InstructionFetch,
    /// Odd address on a data read
    DataRead,
    /// Odd address on a data write
    DataWrite,
}

/// CMPM — compare memory: (Ay)+ vs (Ax)+, set flags, both post-increment
pub fn exec_cmpm(op: u16, size: Size, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let ax = ((op >> 9) & 7) as usize;
    let ay = (op & 7) as usize;

    // Read source from (Ay)+
    let src_addr = regs.read_an(ay);
    let inc = if size == Size::Byte && ay == 7 { 2 } else { size.bytes() };
    regs.write_an(ay, src_addr.wrapping_add(inc));
    let masked_src = src_addr & 0xFFFFFF;
    let src = match size {
        Size::Byte => bus.read_byte(masked_src)? as u32,
        Size::Word => bus.read_word(masked_src).map_err(|e| {
            if e.to_string().contains("alignment") {
                GenesisError::Bus(format!("alignment: odd word read at {masked_src:#010X}|unmasked={src_addr:#010X}"))
            } else { e }
        })? as u32,
        Size::Long => bus.read_long(masked_src).map_err(|e| {
            if e.to_string().contains("alignment") {
                GenesisError::Bus(format!("alignment: odd word read at {masked_src:#010X}|unmasked={src_addr:#010X}"))
            } else { e }
        })?,
    };

    // Read destination from (Ax)+
    let dst_addr = regs.read_an(ax);
    let inc = if size == Size::Byte && ax == 7 { 2 } else { size.bytes() };
    regs.write_an(ax, dst_addr.wrapping_add(inc));
    let masked_dst = dst_addr & 0xFFFFFF;
    let dst = match size {
        Size::Byte => bus.read_byte(masked_dst)? as u32,
        Size::Word => bus.read_word(masked_dst).map_err(|e| {
            if e.to_string().contains("alignment") {
                GenesisError::Bus(format!("alignment: odd word read at {masked_dst:#010X}|unmasked={dst_addr:#010X}"))
            } else { e }
        })? as u32,
        Size::Long => bus.read_long(masked_dst).map_err(|e| {
            if e.to_string().contains("alignment") {
                GenesisError::Bus(format!("alignment: odd word read at {masked_dst:#010X}|unmasked={dst_addr:#010X}"))
            } else { e }
        })?,
    };

    // Compare: dst - src, set flags (X not affected)
    let result = dst.wrapping_sub(src);
    update_flags_cmp(&mut regs.sr, src, dst, result, size);

    Ok(if size == Size::Long { 20 } else { 12 })
}

/// MOVEP — move peripheral: transfers bytes at alternating addresses
pub fn exec_movep(op: u16, regs: &mut Registers, bus: &mut impl Bus) -> Result<u32> {
    let dn      = ((op >> 9) & 7) as usize;
    let an      = (op & 7) as usize;
    let dir_long = op & 0x0040 != 0;  // 1=long, 0=word
    let dir_reg_to_mem = op & 0x0080 != 0;
    
    // Extension word: 16-bit signed displacement
    let disp = bus.read_word(regs.pc)? as i16 as i32;
    regs.pc = regs.pc.wrapping_add(2);
    
    let base = (regs.read_an(an) as i32).wrapping_add(disp) as u32;
    
    if dir_reg_to_mem {
        // Register → memory (alternating bytes at even offsets)
        if dir_long {
            // Long: 4 bytes at base+0, base+2, base+4, base+6
            bus.write_byte(base,                (regs.d[dn] >> 24) as u8)?;
            bus.write_byte(base.wrapping_add(2),(regs.d[dn] >> 16) as u8)?;
            bus.write_byte(base.wrapping_add(4),(regs.d[dn] >>  8) as u8)?;
            bus.write_byte(base.wrapping_add(6), regs.d[dn]        as u8)?;
            Ok(24)
        } else {
            // Word: 2 bytes at base+0, base+2
            bus.write_byte(base,                (regs.d[dn] >>  8) as u8)?;
            bus.write_byte(base.wrapping_add(2), regs.d[dn]        as u8)?;
            Ok(16)
        }
    } else {
        // Memory → register
        if dir_long {
            let b0 = bus.read_byte(base)?                   as u32;
            let b1 = bus.read_byte(base.wrapping_add(2))?   as u32;
            let b2 = bus.read_byte(base.wrapping_add(4))?   as u32;
            let b3 = bus.read_byte(base.wrapping_add(6))?   as u32;
            regs.d[dn] = (b0<<24)|(b1<<16)|(b2<<8)|b3;
            Ok(24)
        } else {
            let b0 = bus.read_byte(base)?                   as u32;
            let b1 = bus.read_byte(base.wrapping_add(2))?   as u32;
            regs.d[dn] = (regs.d[dn] & 0xFFFF0000) | (b0<<8)|b1;
            Ok(16)
        }
    }
}

pub fn push_exception_with_info(
    regs: &mut Registers, bus: &mut impl Bus,
    vector: u32, access_addr: u32, ir: u16,
) -> Result<()> {
    push_exception_with_fault(regs, bus, vector, access_addr, ir, FaultType::InstructionFetch)
}

pub fn push_exception_with_fault(
    regs: &mut Registers, bus: &mut impl Bus,
    vector: u32, access_addr: u32, ir: u16, fault: FaultType,
) -> Result<()> {
    let pc = regs.pc;
    let sr = regs.sr.bits();
    // Switch to supervisor mode BEFORE touching A7 so we always use SSP
    regs.sr.insert(StatusRegister::S);
    regs.sr.remove(StatusRegister::T);

    let sp = if vector == 2 || vector == 3 {
        // Address/bus error: 14-byte frame (M68000 specific format)
        // Layout from lowest address (new SP):
        //   SP+0:  special status word (R/W, FC, in/out)
        //   SP+2:  access address [31:16]
        //   SP+4:  access address [15:0]
        //   SP+6:  IR (instruction register = opword)
        //   SP+8:  SR
        //   SP+A:  PC [31:16]
        //   SP+C:  PC [15:0]
        let special = match fault {
            FaultType::InstructionFetch => (ir & 0xFFE0) | 0x1A,
            FaultType::DataRead         => (ir & 0xFFE0) | 0x11,
            FaultType::DataWrite        => (ir & 0xFFE0) | 0x01,
        };
        // Function code bit 2: supervisor space.
        let special = special | if sr & StatusRegister::S.bits() != 0 { 4 } else { 0 };
        let sp = regs.read_an(7).wrapping_sub(14);
        regs.write_an(7, sp);
        let _ = bus.write_word(sp,                    special);
        let _ = bus.write_word(sp.wrapping_add(2),   (access_addr >> 16) as u16);
        let _ = bus.write_word(sp.wrapping_add(4),    access_addr as u16);
        let _ = bus.write_word(sp.wrapping_add(6),    ir);
        let _ = bus.write_word(sp.wrapping_add(8),    sr);
        let _ = bus.write_word(sp.wrapping_add(0xA), (pc >> 16) as u16);
        let _ = bus.write_word(sp.wrapping_add(0xC),  pc as u16);
        sp
    } else {
        // Standard 6-byte frame: SR then PC
        let sp = regs.read_an(7).wrapping_sub(6);
        regs.write_an(7, sp);
        bus.write_long(sp + 2, pc)?;
        bus.write_word(sp, sr)?;
        sp
    };
    let _ = sp;

    let vec_addr = vector * 4;
    regs.pc = bus.read_long(vec_addr)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divide_timing_depends_on_the_operands() {
        assert_eq!(divu_cycles(0x0001_0000, 1), 10); // overflow
        assert_eq!(divu_cycles(0, 1), 136);   // all quotient bits 0
        assert_eq!(divu_cycles(0xFFFF, 1), 106); // upper 15 bits 1
        assert_eq!(divs_cycles(0x0001_0000, 1), 16);
        assert_eq!(divs_cycles(-0x0001_0000, 1), 18);
        assert_eq!(divs_cycles(0, 1), 150);
        assert_eq!(divs_cycles(0, -1), 152);
        assert_eq!(divs_cycles(-1, 1), 156);
        // 0x8000 does not fit a signed word, but that only shows at the end.
        assert_eq!(divs_cycles(0x8000, 1), 148);
        assert_eq!(divs_cycles(i32::MIN, -1), 18);
    }
}
