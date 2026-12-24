//! Text views of the machine: CPU, memory, VDP and Z80.

use std::fmt::Write;

use genesis_core::rom::Rom;
use genesis_cpu::{cpu::Cpu, registers::StatusRegister, system_bus::SystemBus};
use genesis_disasm::decode::{disassemble, disassemble_range, DisasmResult, MAX_INSTR_BYTES};
use genesis_vdp::{registers::{HScrollMode, VScrollMode}, Cram, Vdp};
use iz80::{Machine, Reg16, Reg8};

use crate::monitor::{peek, CallKind, Tracker, VdpMemory};

macro_rules! line { ($out:expr, $($arg:tt)*) => { let _ = writeln!($out, $($arg)*); } }

// ── 68K ───────────────────────────────────────────────────────────────────────

fn code_bytes(bus: &SystemBus, addr: u32, len: usize) -> Vec<u8> {
    (0..len as u32).map(|i| peek(bus, addr.wrapping_add(i), 1).unwrap_or(0xFF) as u8).collect()
}

pub fn instruction(bus: &SystemBus, pc: u32) -> DisasmResult {
    disassemble(&code_bytes(bus, pc, MAX_INSTR_BYTES), pc & 0xFF_FFFF)
}

pub fn disasm_line(r: &DisasmResult) -> String {
    let bytes = r.bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ");
    format!("${:06X}   {bytes:<29} {}", r.addr, r.text)
}

/// `n` instructions from `addr`; the one at `pc` is marked.
pub fn disasm(out: &mut String, bus: &SystemBus, addr: u32, n: usize, pc: u32) {
    let code = code_bytes(bus, addr, n * MAX_INSTR_BYTES);
    for r in disassemble_range(&code, addr & 0xFF_FFFF, n) {
        line!(out, "  {} {}", if r.addr == pc & 0xFF_FFFF { "▶" } else { " " }, disasm_line(&r));
    }
}

pub fn regs(out: &mut String, cpu: &Cpu) {
    let r = &cpu.regs;
    line!(out, "  D0={:08X}  D1={:08X}  D2={:08X}  D3={:08X}", r.d[0], r.d[1], r.d[2], r.d[3]);
    line!(out, "  D4={:08X}  D5={:08X}  D6={:08X}  D7={:08X}", r.d[4], r.d[5], r.d[6], r.d[7]);
    line!(out, "  A0={:08X}  A1={:08X}  A2={:08X}  A3={:08X}", r.a[0], r.a[1], r.a[2], r.a[3]);
    line!(out, "  A4={:08X}  A5={:08X}  A6={:08X}  A7={:08X}", r.a[4], r.a[5], r.a[6], r.read_an(7));
    line!(out, "  PC={:08X} SSP={:08X} USP={:08X}  cycles={}", r.pc, r.ssp, r.usp, cpu.cycles);
    line!(out, "  SR={:04X} {}{}", r.sr.bits(), sr_flags(r.sr),
        if cpu.halted { "  stopped, waiting for an interrupt" } else { "" });
}

pub fn sr_flags(sr: StatusRegister) -> String {
    let flag = |f, c| if sr.contains(f) { c } else { '-' };
    use StatusRegister as S;
    format!("[{}{} IPL={} {}{}{}{}{}]", flag(S::T, 'T'), flag(S::S, 'S'), sr.interrupt_mask(),
        flag(S::X, 'X'), flag(S::N, 'N'), flag(S::Z, 'Z'), flag(S::V, 'V'), flag(S::C, 'C'))
}

pub fn backtrace(out: &mut String, cpu: &Cpu, bus: &SystemBus, tracker: &Tracker) {
    line!(out, "  #0  ${:06X}", cpu.regs.pc & 0xFF_FFFF);
    for (i, c) in tracker.calls.list.iter().rev().enumerate() {
        let how = match c.kind {
            CallKind::Subroutine => format!("called from ${:06X}", c.from & 0xFF_FFFF),
            CallKind::Interrupt(level) => format!("level {level} interrupt before ${:06X}", c.from & 0xFF_FFFF),
            CallKind::Exception(v @ 32..) => format!("TRAP #{} at ${:06X}", v - 32, c.from & 0xFF_FFFF),
            CallKind::Exception(v) => format!("exception, vector {v}, at ${:06X}", c.from & 0xFF_FFFF),
        };
        line!(out, "  #{:<2} ${:06X} {how}, returns to ${:06X}{}", i + 1, c.target & 0xFF_FFFF,
            c.ret & 0xFF_FFFF,
            if c.intact(bus) { "" } else { "  (return address since overwritten)" });
    }
}

pub fn hex_dump(out: &mut String, bytes: &[u8], base: u32) {
    for (i, row) in bytes.chunks(16).enumerate() {
        let hex: String = (0..16).map(|c| {
            let gap = if c == 8 { " " } else { "" };
            row.get(c).map_or(format!("{gap}   "), |b| format!("{gap}{b:02X} "))
        }).collect();
        let text: String = row.iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '.' }).collect();
        line!(out, "  ${:06X}  {hex} |{text}|", base as usize + i * 16);
    }
}

pub fn rom_info(out: &mut String, rom: &Rom) {
    let h = &rom.header;
    line!(out, "  System    : {}", h.system_name);
    line!(out, "  Name      : {}", h.overseas_name);
    line!(out, "  Serial    : {}", h.serial);
    line!(out, "  Checksum  : ${:04X} ({})", h.checksum, if rom.verify_checksum() { "OK" } else { "FAIL" });
    line!(out, "  ROM range : ${:06X}-${:06X}  ({} KB)", h.rom_start, h.rom_end, rom.data.len() / 1024);
    line!(out, "  RAM range : ${:06X}-${:06X}", h.ram_start, h.ram_end);
    line!(out, "  Region    : {}", h.region);
    line!(out, "\n  Exception vectors:");
    for (name, at) in [("SSP", 0x00), ("PC (reset)", 0x04), ("Bus error", 0x08), ("Addr error", 0x0C),
                       ("Illegal", 0x10), ("HBlank", 0x70), ("VBlank", 0x78)] {
        let bytes = rom.data.get(at..at + 4).map_or([0; 4], |b| b.try_into().unwrap());
        line!(out, "    {name:<10} ${:08X}", u32::from_be_bytes(bytes));
    }
}

// ── VDP ───────────────────────────────────────────────────────────────────────

pub fn vdp(out: &mut String, vdp: &Vdp) {
    let r = &vdp.regs;
    let on = |b: bool| if b { "on" } else { "off" };
    for (i, row) in r.raw[..24].chunks(8).enumerate() {
        let regs: Vec<_> = row.iter().enumerate().map(|(j, v)| format!("R{:<2}={v:02X}", i * 8 + j)).collect();
        line!(out, "  {}", regs.join("  "));
    }
    line!(out, "  Display        {}, {}x{}, {}", on(r.display_enabled()), r.screen_width(), r.screen_height(),
        if vdp.is_pal() { "PAL" } else { "NTSC" });
    line!(out, "  Interlace      {}", ["off", "mode 1 (same tiles in both fields)", "mode 2 (double resolution)"]
        [r.interlace_mode() as usize]);
    line!(out, "  Shadow/hilite  {}", on(r.raw[12] & 8 != 0));
    line!(out, "  Left column    {}", if r.raw[0] & 0x20 != 0 { "blanked" } else { "shown" });
    line!(out, "  V interrupt    {}", on(r.v_int_enabled()));
    line!(out, "  H interrupt    {}, every {} line(s)", on(r.h_int_enabled()), r.h_int_counter() as u32 + 1);
    let (w, h) = (r.plane_w().cells(), r.plane_h().cells());
    line!(out, "  Plane A        ${:04X}, {w}x{h} cells", r.plane_a_base());
    line!(out, "  Plane B        ${:04X}, {w}x{h} cells", r.plane_b_base());
    let (right, hp) = r.window_h_pos();
    let (down, vp) = r.window_v_pos();
    line!(out, "  Window         ${:04X}, columns {} {}, or lines {} {}", r.window_base(),
        if right { "from pixel" } else { "before pixel" }, hp * 16,
        if down { "from" } else { "before" }, vp * 8);
    line!(out, "  Sprite table   ${:04X}", r.sprite_base());
    line!(out, "  H scroll       ${:04X}, {}", r.hscroll_base(), match r.hscroll_mode() {
        HScrollMode::FullScreen => "whole screen",
        HScrollMode::Repeat8Lines => "first 8 entries repeated (invalid mode)",
        HScrollMode::PerCell => "per 8 lines",
        HScrollMode::PerLine => "per line",
    });
    line!(out, "  V scroll       {}", match r.vscroll_mode() {
        VScrollMode::FullScreen => "whole screen",
        VScrollMode::Per2Cell => "per 2 columns",
    });
    line!(out, "  Backdrop       palette {} colour {}", r.bg_palette(), r.bg_colour());
    line!(out, "  Data port      {:?} at ${:04X}, auto-increment {}", vdp.access_mode(), vdp.vram_addr(), r.auto_inc());
    let copy_source = r.raw[21] as u32 | (r.raw[22] as u32) << 8;
    line!(out, "  DMA            {}, {}, length register ${:04X}", on(r.dma_enabled()), match r.dma_mode() {
        2 => "VRAM fill".to_string(),
        3 => format!("VRAM copy from ${copy_source:04X}"),
        _ => format!("68K transfer from ${:06X}", r.dma_source()),
    }, r.dma_length());
    let s = vdp.status_peek();
    let set: Vec<_> = [(0x200, "FIFO empty"), (0x100, "FIFO full"), (0x80, "V interrupt"), (0x40, "sprite overflow"),
        (0x20, "sprite collision"), (0x10, "odd frame"), (8, "V-blank"), (4, "H-blank"), (2, "DMA busy"), (1, "PAL")]
        .iter().filter(|(bit, _)| s & bit != 0).map(|(_, name)| *name).collect();
    line!(out, "  Status         ${s:04X}: {}", set.join(", "));
}

pub fn vdp_dump(out: &mut String, vdp: &Vdp, memory: VdpMemory, start: u32, len: usize) {
    let bytes = memory.bytes(vdp);
    let start = (start as usize).min(bytes.len());
    hex_dump(out, &bytes[start..(start + len).min(bytes.len())], start as u32);
}

/// Raw values and, below, 24-bit RGB. `swatches` adds terminal colours.
pub fn palette(out: &mut String, vdp: &Vdp, swatches: bool) {
    for (n, colours) in vdp.cram.0.chunks(16).enumerate() {
        let raw: Vec<_> = colours.iter().map(|c| format!("{c:04X}  ")).collect();
        let rgb: Vec<_> = colours.iter().map(|&c| {
            let [r, g, b, _] = Cram::to_rgba(c);
            if swatches { format!("\x1b[48;2;{r};{g};{b}m      \x1b[0m") } else { format!("{r:02X}{g:02X}{b:02X}") }
        }).collect();
        line!(out, "  {n}  {}", raw.join(" ").trim_end());
        line!(out, "     {}", rgb.join(" "));
    }
}

fn attributes(entry: u16) -> String {
    let flag = |bit: u16, c| if entry & bit != 0 { c } else { '-' };
    format!("pal {} {}{}{}", entry >> 13 & 3, flag(0x8000, 'P'), flag(0x1000, 'V'), flag(0x0800, 'H'))
}

/// Sprites in drawing order, following the links as the VDP does.
pub fn sprites(out: &mut String, vdp: &Vdp) {
    let base = vdp.regs.sprite_base() as u16;
    let limit = if vdp.regs.is_h40() { 80 } else { 64 };
    line!(out, "   #      x     y  size  tile  attributes (P priority, V/H flip)");
    let mut seen = [false; 80];
    let mut i = 0usize;
    while i < limit && !seen[i] {
        seen[i] = true;
        let word = |n: u16| vdp.vram.read_word(base.wrapping_add(i as u16 * 8 + n));
        let (y, size, attr, x) = (word(0) & 0x1FF, word(2), word(4), word(6) & 0x1FF);
        line!(out, "  {i:2}  {:5} {:5}  {}x{}   ${:03X}  {}", x as i32 - 128, y as i32 - 128,
            (size >> 10 & 3) + 1, (size >> 8 & 3) + 1, attr & 0x7FF, attributes(attr));
        i = (size & 0x7F) as usize;
        if i == 0 { return; }
    }
    line!(out, "  (list ends at link {i}: {})", if i < limit { "already drawn" } else { "beyond the table" });
}

/// Cells of plane `a`, `b` or window `w`.
pub fn nametable(out: &mut String, vdp: &Vdp, plane: &str, [x, y, w, h]: [u32; 4]) -> Result<(), String> {
    let r = &vdp.regs;
    let (base, cells_w, cells_h) = plane_layout(vdp, plane)?;
    if x >= cells_w || y >= cells_h { return Err(format!("plane {plane} has {cells_w}x{cells_h} cells")); }
    let cell = |x: u32, y: u32| {
        let addr = base.wrapping_add((y * cells_w + x) * 2) as u16;
        (addr, vdp.vram.read_word(addr))
    };
    if (w, h) == (1, 1) {
        let (addr, e) = cell(x, y);
        line!(out, "  cell {x},{y} at ${addr:04X} = ${e:04X}: tile ${:03X} (VRAM ${:04X}), {}",
            e & 0x7FF, (e & 0x7FF) * 32, attributes(e));
        return Ok(());
    }
    line!(out, "  base ${base:04X}, {cells_w}x{cells_h} cells, screen {}x{}; tile, palette, flags (P priority, V/H flip)",
        r.screen_width() / 8, r.screen_height() / 8);
    let header: String = (x..cells_w.min(x + w)).map(|c| format!(" {c:<8}")).collect();
    line!(out, "       {}", header.trim_end());
    for row in y..cells_h.min(y.saturating_add(h)) {
        let cells: String = (x..cells_w.min(x + w)).map(|c| {
            let (_, e) = cell(c, row);
            let flag = |bit: u16, c| if e & bit != 0 { c } else { '-' };
            format!(" {:03X}:{}{}{}{}", e & 0x7FF, e >> 13 & 3, flag(0x8000, 'P'), flag(0x1000, 'V'), flag(0x0800, 'H'))
        }).collect();
        line!(out, "  {row:3}  {cells}");
    }
    Ok(())
}

/// Nametable address and size in cells.
pub fn plane_layout(vdp: &Vdp, plane: &str) -> Result<(u32, u32, u32), String> {
    let r = &vdp.regs;
    let (w, h) = (r.plane_w().cells(), r.plane_h().cells());
    match plane {
        "a" => Ok((r.plane_a_base(), w, h)),
        "b" => Ok((r.plane_b_base(), w, h)),
        "w" => Ok((r.window_base(), r.window_width_cells(), 32)),
        _ => Err(format!("unknown plane '{plane}' (use a, b or w)")),
    }
}

// ── Z80 ───────────────────────────────────────────────────────────────────────

pub fn z80(out: &mut String, bus: &mut SystemBus) {
    let apu = &bus.apu;
    let r = apu.z80.cpu.immutable_registers();
    let v = |reg| r.get16(reg);
    line!(out, "  PC={:04X}  SP={:04X}  AF={:04X}  BC={:04X}  DE={:04X}  HL={:04X}  IX={:04X}  IY={:04X}",
        r.pc(), v(Reg16::SP), v(Reg16::AF), v(Reg16::BC), v(Reg16::DE), v(Reg16::HL), v(Reg16::IX), v(Reg16::IY));
    let f = r.get8(Reg8::F);
    let flags: String = "SZ5H3PNC".chars().enumerate()
        .map(|(i, c)| if f & (0x80 >> i) != 0 { c } else { '-' }).collect();
    let (enabled, mode) = r.get_interrupt_mode();
    line!(out, "  flags [{flags}]  interrupts {} mode {mode}  68K bank ${:06X}  cycles={}",
        if enabled { "on" } else { "off" }, apu.z80.bus.bank_start(), apu.z80.cycles);
    line!(out, "  {}", if apu.in_reset { "held in reset by the 68K" }
        else if apu.bus_req { "paused: the 68K has the bus" }
        else if apu.z80.is_halted() { "halted, waiting for an interrupt" }
        else { "running" });
    let pc = apu.z80.pc();
    z80_disasm(out, bus, pc, 4);
}

/// Reads for the disassembler, noting how far it looked; writes go nowhere.
struct Z80Peek<'a> { bus: &'a mut SystemBus, start: u16, len: u16 }
impl Machine for Z80Peek<'_> {
    fn peek(&mut self, address: u16) -> u8 {
        self.len = self.len.max(address.wrapping_sub(self.start).wrapping_add(1));
        self.bus.apu.z80.bus.read_z80_space(address)
    }
    fn poke(&mut self, _: u16, _: u8) {}
    fn port_in(&mut self, _: u16) -> u8 { 0xFF }
    fn port_out(&mut self, _: u16, _: u8) {}
}

pub fn z80_disasm(out: &mut String, bus: &mut SystemBus, addr: u16, n: usize) {
    let pc = bus.apu.z80.pc();
    let mut at = addr;
    for _ in 0..n {
        // A new decoder each time: disassembly leaves index prefixes set.
        let mut cpu = iz80::Cpu::new();
        cpu.registers().set_pc(at);
        let mut mem = Z80Peek { bus, start: at, len: 0 };
        let mut text = cpu.disasm_instruction(&mut mem);
        // The PC is left before any immediate operand, but that was read. iz80
        // also reads a byte it does not use for every operand like (HL), so a
        // single extra byte only counts if it is shown.
        let decoded = cpu.immutable_registers().pc().wrapping_sub(at);
        let read = mem.len;
        let last = mem.peek(at.wrapping_add(decoded));
        let relative = matches!(mem.peek(at), 0x10 | 0x18 | 0x20 | 0x28 | 0x30 | 0x38);
        let unused = read == decoded + 1 && !relative && !text.contains(&format!("{last:02x}h"));
        let len = if unused { decoded } else { read };
        let bytes: Vec<u8> = (0..len)
            .map(|i| bus.apu.z80.bus.read_z80_space(at.wrapping_add(i))).collect();
        let next = at.wrapping_add(len);
        if let [0x10 | 0x18 | 0x20 | 0x28 | 0x30 | 0x38, offset] = bytes[..] {
            let _ = write!(text, "  ; {:04X}", next.wrapping_add(offset as i8 as u16));
        }
        let hex: String = bytes.iter().map(|b| format!("{b:02X} ")).collect();
        line!(out, "  {} {at:04X}   {hex:<13}{text}", if at == pc { "▶" } else { " " });
        at = next;
    }
}
