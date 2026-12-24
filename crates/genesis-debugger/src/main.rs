//! geodbg — Genesis M68000 step debugger
//!
//! Usage:
//!   geodbg <rom.bin>               # launch interactive REPL
//!   geodbg <rom.bin> --info        # print ROM header and vectors, then exit
//!   geodbg <rom.bin> --disasm      # disassemble from entry point, then exit
//!   geodbg <rom.bin> --disasm-at ADDR
//!
//! Interactive commands:
//!   s / step [N]      step N instructions (default 1)
//!   c / continue      run until breakpoint or Ctrl-C
//!   b / break ADDR    set breakpoint at hex address
//!   bl                list breakpoints
//!   bc N              clear breakpoint N
//!   r / regs          print all registers
//!   d / disasm [N]    disassemble N instructions at PC (default 10)
//!   x / mem ADDR [N]  hex dump N bytes at ADDR (default 64)
//!   sr                print status register flags
//!   reset             reset CPU to initial vectors
//!   info              print ROM header
//!   q / quit          exit

use std::collections::HashSet;
use std::io::{self, Write};

use genesis_core::rom::Rom;
use genesis_cpu::{
    cpu::Cpu,
    registers::StatusRegister,
    system_bus::SystemBus,
};
use genesis_disasm::decode::disassemble_range;

// ── State ─────────────────────────────────────────────────────────────────────

struct Debugger {
    cpu:         Cpu,
    bus:         SystemBus,
    breakpoints: HashSet<u32>,
    bp_counter:  usize,
    bp_list:     Vec<u32>,   // ordered for display
    rom:         Rom,        // kept for info/disasm commands
}

impl Debugger {
    fn new(rom_bytes: &[u8]) -> Result<Self, String> {
        let rom = Rom::load(rom_bytes).map_err(|e| e.to_string())?;
        let rom2 = Rom::load(rom_bytes).map_err(|e| e.to_string())?;
        let mut bus = SystemBus::new(rom2);
        let cpu = Cpu::new(&mut bus).map_err(|e| e.to_string())?;
        Ok(Debugger {
            cpu,
            bus,
            breakpoints: HashSet::new(),
            bp_counter: 0,
            bp_list: vec![],
            rom,
        })
    }

    fn reset(&mut self) {
        let _ = self.cpu.regs.pc;   // silence warning
        self.cpu.regs.ssp = bus_read_long_raw(&self.bus, 0);
        self.cpu.regs.pc  = bus_read_long_raw(&self.bus, 4);
        self.cpu.regs.write_an(7, self.cpu.regs.ssp);
        self.cpu.cycles = 0;
        self.cpu.halted = false;
        self.cpu.pending_irq = None;
        println!("CPU reset. PC=${:06X} SSP=${:08X}",
            self.cpu.regs.pc, self.cpu.regs.ssp);
    }

    fn step(&mut self, n: usize) {
        for i in 0..n {
            let pc = self.cpu.regs.pc;
            match self.cpu.step(&mut self.bus) {
                Ok(cycles) => {
                    if n == 1 || (n <= 10) {
                        self.print_step(pc, cycles);
                    }
                    if self.breakpoints.contains(&self.cpu.regs.pc) {
                        println!("  *** Breakpoint hit at ${:06X}", self.cpu.regs.pc);
                        if i + 1 < n { println!("  (stepped {}/{} instructions)", i+1, n); }
                        return;
                    }
                }
                Err(e) => {
                    println!("  CPU error at ${pc:06X}: {e}");
                    return;
                }
            }
        }
        if n > 10 {
            self.print_step(self.cpu.regs.pc, 0);
        }
    }

    fn run(&mut self) {
        println!("Running... (Ctrl-C to break)");
        let mut count = 0u64;
        loop {
            let pc = self.cpu.regs.pc;
            match self.cpu.step(&mut self.bus) {
                Ok(_) => {
                    count += 1;
                    if self.breakpoints.contains(&self.cpu.regs.pc) {
                        println!("  Breakpoint at ${:06X} after {count} instructions",
                            self.cpu.regs.pc);
                        self.disasm(6);
                        return;
                    }
                }
                Err(e) => {
                    println!("  Stopped at ${pc:06X} after {count} instructions: {e}");
                    return;
                }
            }
        }
    }

    fn print_step(&mut self, _pc: u32, _cycles: u32) {
        let pc = self.cpu.regs.pc;
        if let Some(bytes) = Some(bus_peek(&mut self.bus, pc, 8)) {
            let results = disassemble_range(&bytes, pc, 1);
            if let Some(r) = results.first() {
                println!("  ${:06X}  {:<18}  {}", r.addr,
                    r.bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" "),
                    r.text);
            }
        }
    }

    fn print_regs(&self) {
        let r = &self.cpu.regs;
        println!("  ┌── Data ─────────────────────────────────────────────────────┐");
        println!("  │ D0={:08X}  D1={:08X}  D2={:08X}  D3={:08X} │",
            r.d[0], r.d[1], r.d[2], r.d[3]);
        println!("  │ D4={:08X}  D5={:08X}  D6={:08X}  D7={:08X} │",
            r.d[4], r.d[5], r.d[6], r.d[7]);
        println!("  ├── Address ───────────────────────────────────────────────────┤");
        println!("  │ A0={:08X}  A1={:08X}  A2={:08X}  A3={:08X} │",
            r.a[0], r.a[1], r.a[2], r.a[3]);
        println!("  │ A4={:08X}  A5={:08X}  A6={:08X}               │",
            r.a[4], r.a[5], r.a[6]);
        println!("  ├── Control ───────────────────────────────────────────────────┤");
        println!("  │ PC ={:08X}  SSP={:08X}  USP={:08X}           │",
            r.pc, r.ssp, r.usp);
        println!("  │ SR ={:04X}  {}  cycles={}",
            r.sr.bits(), fmt_sr(r.sr), self.cpu.cycles);
        println!("  └──────────────────────────────────────────────────────────────┘");
    }

    fn disasm(&mut self, n: usize) {
        let pc = self.cpu.regs.pc;
        if let Some(bytes) = Some(bus_peek(&mut self.bus, pc, n * 6 + 4)) {
            let results = disassemble_range(&bytes, pc, n);
            println!("  {:<10} {:<18} {}", "Address", "Bytes", "Instruction");
            println!("  {}", "─".repeat(52));
            for r in &results {
                let bytes_str: String = r.bytes.iter()
                    .map(|b| format!("{b:02X}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let marker = if r.addr == pc { "▶" } else { " " };
                println!("  {} ${:06X}   {:<18} {}",
                    marker, r.addr, bytes_str, r.text);
            }
        } else {
            println!("  (cannot read memory at ${pc:06X})");
        }
    }

    fn disasm_at(&self, addr: u32, n: usize) {
        // Try ROM first, then bus
        let offset = addr as usize;
        if offset < self.rom.data.len() {
            let data = &self.rom.data[offset..];
            let results = disassemble_range(data, addr, n);
            println!("  {:<10} {:<18} {}", "Address", "Bytes", "Instruction");
            println!("  {}", "─".repeat(52));
            for r in &results {
                let bytes_str: String = r.bytes.iter()
                    .map(|b| format!("{b:02X}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                println!("  ${:06X}   {:<18} {}", r.addr, bytes_str, r.text);
            }
        } else {
            println!("  Address ${addr:06X} out of ROM range");
        }
    }

    fn hex_dump(&mut self, addr: u32, len: usize) {
        let bytes = bus_peek(&mut self.bus, addr, len);
        let mut offset = 0;
        while offset < bytes.len() {
            let row_addr = addr + offset as u32;
            let row = &bytes[offset..(offset + 16).min(bytes.len())];
            print!("  ${row_addr:06X}  ");
            for (i, b) in row.iter().enumerate() {
                if i == 8 { print!(" "); }
                print!("{b:02X} ");
            }
            // Pad if short row
            for i in row.len()..16 {
                if i == 8 { print!(" "); }
                print!("   ");
            }
            print!(" |");
            for b in row {
                let c = *b as char;
                print!("{}", if c.is_ascii_graphic() { c } else { '.' });
            }
            println!("|");
            offset += 16;
        }
    }

    fn add_breakpoint(&mut self, addr: u32) {
        if self.breakpoints.insert(addr) {
            self.bp_list.push(addr);
            self.bp_counter += 1;
            println!("  Breakpoint {} set at ${addr:06X}", self.bp_counter);
        } else {
            println!("  Breakpoint already exists at ${addr:06X}");
        }
    }

    fn list_breakpoints(&self) {
        if self.bp_list.is_empty() {
            println!("  No breakpoints set.");
        } else {
            for (i, addr) in self.bp_list.iter().enumerate() {
                println!("  {} ${:06X}", i + 1, addr);
            }
        }
    }

    fn clear_breakpoint(&mut self, n: usize) {
        if n == 0 || n > self.bp_list.len() {
            println!("  Invalid breakpoint number.");
        } else {
            let addr = self.bp_list.remove(n - 1);
            self.breakpoints.remove(&addr);
            println!("  Breakpoint {n} (${addr:06X}) cleared.");
        }
    }
}

// ── SystemBus helpers ─────────────────────────────────────────────────────────

fn bus_read_long_raw(bus: &SystemBus, offset: usize) -> u32 {
    if offset + 3 < bus.rom.data.len() {
        u32::from_be_bytes([
            bus.rom.data[offset],
            bus.rom.data[offset+1],
            bus.rom.data[offset+2],
            bus.rom.data[offset+3],
        ])
    } else {
        0
    }
}

fn bus_peek(bus: &mut SystemBus, addr: u32, len: usize) -> Vec<u8> {
    use genesis_core::bus::Bus;
    let mut buf = Vec::with_capacity(len);
    for i in 0..len as u32 {
        match bus.read_byte(addr.wrapping_add(i)) {
            Ok(b) => buf.push(b),
            Err(_) => buf.push(0xFF),
        }
    }
    buf
}

// ── SR formatter ──────────────────────────────────────────────────────────────

fn fmt_sr(sr: StatusRegister) -> String {
    let t = if sr.contains(StatusRegister::T)  { 'T' } else { '-' };
    let s = if sr.contains(StatusRegister::S)  { 'S' } else { '-' };
    let im = sr.interrupt_mask();
    let x = if sr.contains(StatusRegister::X)  { 'X' } else { '-' };
    let n = if sr.contains(StatusRegister::N)  { 'N' } else { '-' };
    let z = if sr.contains(StatusRegister::Z)  { 'Z' } else { '-' };
    let v = if sr.contains(StatusRegister::V)  { 'V' } else { '-' };
    let c = if sr.contains(StatusRegister::C)  { 'C' } else { '-' };
    format!("[{t}{s} IPL={im} {x}{n}{z}{v}{c}]")
}

// ── ROM info ──────────────────────────────────────────────────────────────────

fn print_info(rom: &Rom) {
    let h = &rom.header;
    println!("┌─ ROM Info ─────────────────────────────");
    println!("│ System    : {}", h.system_name);
    println!("│ Name      : {}", h.overseas_name);
    println!("│ Serial    : {}", h.serial);
    println!("│ Checksum  : ${:04X} ({})", h.checksum,
        if rom.verify_checksum() { "OK ✓" } else { "FAIL ✗" });
    println!("│ ROM range : ${:06X}–${:06X}  ({} KB)",
        h.rom_start, h.rom_end, rom.data.len() / 1024);
    println!("│ RAM range : ${:06X}–${:06X}", h.ram_start, h.ram_end);
    println!("│ Region    : {}", h.region);
    println!("└────────────────────────────────────────");

    let r32 = |off: usize| u32::from_be_bytes(
        rom.data[off..off+4].try_into().unwrap_or([0;4]));
    println!("\n  Exception vectors:");
    println!("    SSP        ${:08X}", r32(0x00));
    println!("    PC (reset) ${:08X}", r32(0x04));
    println!("    Bus error  ${:08X}", r32(0x08));
    println!("    Addr error ${:08X}", r32(0x0C));
    println!("    Illegal    ${:08X}", r32(0x10));
    println!("    HBlank     ${:08X}", r32(0x70));
    println!("    VBlank     ${:08X}", r32(0x78));
}

// ── Help ──────────────────────────────────────────────────────────────────────

fn print_help() {
    println!("  Commands:");
    println!("    s / step [N]       step N instructions (default 1)");
    println!("    c / continue       run until breakpoint or error");
    println!("    r / regs           show all registers");
    println!("    d / disasm [N]     disassemble N instrs at PC (default 10)");
    println!("    da ADDR [N]        disassemble at address");
    println!("    x / mem ADDR [N]   hex dump N bytes (default 64)");
    println!("    b ADDR             set breakpoint");
    println!("    bl                 list breakpoints");
    println!("    bc N               clear breakpoint N");
    println!("    info               ROM header");
    println!("    reset              reset CPU");
    println!("    q / quit           exit");
}

// ── REPL ──────────────────────────────────────────────────────────────────────

fn repl(dbg: &mut Debugger) {
    let mut last_cmd = String::new();

    println!("\n  Type 'help' for commands, 'q' to quit.");
    println!();
    dbg.disasm(6);
    println!();

    loop {
        print!("geodbg> ");
        io::stdout().flush().unwrap();

        let mut line = String::new();
        if io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
            break; // EOF / Ctrl-D
        }
        let line = line.trim().to_string();
        let cmd = if line.is_empty() { last_cmd.clone() } else { line.clone() };
        if !line.is_empty() { last_cmd = cmd.clone(); }

        let parts: Vec<&str> = cmd.split_whitespace().collect();
        if parts.is_empty() { continue; }

        match parts[0] {
            "q" | "quit" | "exit" => break,
            "help" | "h" | "?" => print_help(),

            "s" | "step" => {
                let n = parts.get(1)
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(1);
                dbg.step(n);
                println!();
                dbg.disasm(4);
            }

            "c" | "continue" | "run" => {
                dbg.run();
                println!();
                dbg.print_regs();
            }

            "r" | "regs" => dbg.print_regs(),

            "d" | "disasm" => {
                let n = parts.get(1)
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(10);
                dbg.disasm(n);
            }

            "da" => {
                if let Some(addr_str) = parts.get(1) {
                    let addr = parse_addr(addr_str);
                    let n = parts.get(2)
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(16);
                    dbg.disasm_at(addr, n);
                } else {
                    println!("  Usage: da ADDR [N]");
                }
            }

            "x" | "mem" => {
                if let Some(addr_str) = parts.get(1) {
                    let addr = parse_addr(addr_str);
                    let n = parts.get(2)
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(64);
                    dbg.hex_dump(addr, n);
                } else {
                    println!("  Usage: x ADDR [N]");
                }
            }

            "b" | "break" => {
                if let Some(addr_str) = parts.get(1) {
                    let addr = parse_addr(addr_str);
                    dbg.add_breakpoint(addr);
                } else {
                    println!("  Usage: b ADDR");
                }
            }

            "bl" => dbg.list_breakpoints(),

            "bc" => {
                if let Some(n) = parts.get(1).and_then(|s| s.parse::<usize>().ok()) {
                    dbg.clear_breakpoint(n);
                } else {
                    println!("  Usage: bc N");
                }
            }

            "info" => print_info(&dbg.rom),

            "reset" => {
                dbg.reset();
                dbg.disasm(6);
            }

            "sr" => {
                let sr = dbg.cpu.regs.sr;
                println!("  SR = ${:04X}  {}", sr.bits(), fmt_sr(sr));
            }

            other => println!("  Unknown command: '{other}'. Type 'help'."),
        }
        println!();
    }
}

fn parse_addr(s: &str) -> u32 {
    let s = s.trim_start_matches("0x").trim_start_matches("$");
    u32::from_str_radix(s, 16).unwrap_or_else(|_| {
        eprintln!("  Invalid address: {s}");
        0
    })
}

// ── Entry point ───────────────────────────────────────────────────────────────

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: geodbg <rom.bin> [--info] [--disasm] [--disasm-at ADDR]");
        std::process::exit(1);
    }

    let path = &args[1];
    let bytes = std::fs::read(path).unwrap_or_else(|e| {
        eprintln!("Error reading {path}: {e}");
        std::process::exit(1);
    });

    // Non-interactive flags
    if args.contains(&"--info".to_string()) {
        let rom = Rom::load(&bytes).unwrap_or_else(|e| {
            eprintln!("{e}"); std::process::exit(1);
        });
        print_info(&rom);
        return;
    }

    if args.contains(&"--disasm".to_string()) {
        let rom = Rom::load(&bytes).unwrap_or_else(|e| {
            eprintln!("{e}"); std::process::exit(1);
        });
        let pc = u32::from_be_bytes([
            rom.data[4], rom.data[5], rom.data[6], rom.data[7]
        ]);
        println!("Entry point: ${pc:06X}");
        let data = &rom.data[pc as usize..];
        let results = disassemble_range(data, pc, 32);
        for r in results {
            let bytes_str: String = r.bytes.iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(" ");
            println!("  ${:06X}   {:<18} {}", r.addr, bytes_str, r.text);
        }
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--disasm-at") {
        if let Some(addr_str) = args.get(pos + 1) {
            let rom = Rom::load(&bytes).unwrap_or_else(|e| {
                eprintln!("{e}"); std::process::exit(1);
            });
            let addr = parse_addr(addr_str);
            let offset = addr as usize;
            if offset < rom.data.len() {
                let results = disassemble_range(&rom.data[offset..], addr, 32);
                for r in results {
                    let bytes_str: String = r.bytes.iter()
                        .map(|b| format!("{b:02X}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    println!("  ${:06X}   {:<18} {}", r.addr, bytes_str, r.text);
                }
            }
        }
        return;
    }

    // Interactive mode
    let mut dbg = Debugger::new(&bytes).unwrap_or_else(|e| {
        eprintln!("Error loading ROM: {e}");
        std::process::exit(1);
    });

    let rom_name = dbg.rom.header.overseas_name.trim().to_string();
    println!("geodbg — Genesis Debugger");
    println!("ROM: {rom_name}");
    println!("PC=${:06X}  SSP=${:08X}",
        dbg.cpu.regs.pc, dbg.cpu.regs.ssp);

    repl(&mut dbg);
    println!("Goodbye.");
}
