//! APU — Z80 CPU + YM2612 (FM) + SN76489 (PSG)
//!
//! This module owns the Z80 secondary CPU and the two audio chips.
//! The Z80 drives both chips via memory-mapped I/O within its own address space.
//!
//! Z80 address map:
//!   0x0000–0x1FFF  Z80 RAM (8 KB, mirrored to 0x3FFF)
//!   0x4000–0x4001  YM2612 part-1 address / data
//!   0x4002–0x4003  YM2612 part-2 address / data
//!   0x6000         Bank register (shift in one bit per write)
//!   0x6100 / 0x7F11  PSG write port
//!   0x8000–0xFFFF  68K address-space window (32 KB, bank-selected)

pub mod psg;
pub mod ym2612;
pub use psg::Psg;
pub use ym2612::Ym2612;

use iz80::{Cpu, Machine};

// ── Z80 bus ───────────────────────────────────────────────────────────────────

/// The Z80's view of its address space.
pub struct Z80Bus {
    /// 8 KB of Z80-local RAM (addresses 0x0000–0x1FFF, mirrored to 0x3FFF)
    pub ram: Box<[u8; 0x2000]>,

    /// 9-bit bank register: selects a 32 KB window into the 68K address space
    /// at 0x8000–0xFFFF.  Loaded one bit at a time via writes to 0x6000.
    bank_addr:      u16,
    bank_bits_left: u8,   // bits still to shift in before register is complete
    /// Set to true when the bank register changes; cleared by SystemBus after
    /// it refreshes `bank_window` from 68K memory.
    pub bank_changed: bool,

    /// Cached copy of the 32 KB 68K bank window refreshed by the 68K side.
    pub bank_window: Box<[u8; 0x8000]>,

    // ── Audio-chip register state (stubs — filled in by Steps 16-24) ──────────
    /// YM2612 address latch (part 0/1)
    pub ym2612_addr: [u8; 2],
    /// YM2612 write queue: (part, addr, data) tuples waiting to be processed
    pub ym2612_writes: Vec<(u8, u8, u8)>,
    /// PSG write queue: bytes waiting to be processed
    pub psg_writes: Vec<u8>,
}

impl Z80Bus {
    pub fn new() -> Self {
        Z80Bus {
            ram:            Box::new([0u8; 0x2000]),
            bank_addr:      0,
            bank_bits_left: 9,
            bank_changed:   false,
            bank_window:    Box::new([0xFFu8; 0x8000]),
            ym2612_addr:    [0; 2],
            ym2612_writes:  Vec::new(),
            psg_writes:     Vec::new(),
        }
    }

    /// Refresh the 32 KB bank window from 68K ROM/RAM.
    /// `rom` is the full ROM byte slice; `ram` is the 64 KB work RAM.
    pub fn refresh_bank_window(&mut self, rom: &[u8], ram: &[u8]) {
        let start = self.bank_start() as usize;
        for i in 0..0x8000usize {
            let addr = start.wrapping_add(i);
            self.bank_window[i] = match addr {
                a if a <= 0x3FFFFF => *rom.get(a).unwrap_or(&0xFF),
                a if a >= 0xFF0000 => *ram.get(a & 0xFFFF).unwrap_or(&0),
                _ => 0xFF,
            };
        }
        self.bank_changed = false;
    }

    /// The 68K byte address of the start of the current bank window.
    pub fn bank_start(&self) -> u32 {
        (self.bank_addr as u32) << 15
    }

    fn shift_bank_bit(&mut self, val: u8) {
        self.bank_addr = (self.bank_addr >> 1) | (((val & 1) as u16) << 8);
        self.bank_bits_left = self.bank_bits_left.saturating_sub(1);
        if self.bank_bits_left == 0 {
            self.bank_bits_left = 9;
            self.bank_changed = true; // full 9-bit value just latched
        }
    }

    /// Read from the Z80-visible address space.
    /// Used both by the Z80 CPU and by the 68K when it accesses $A00000-$A0FFFF.
    pub fn read_z80_space(&mut self, address: u16) -> u8 {
        match address {
            0x0000..=0x1FFF => self.ram[address as usize],
            0x2000..=0x3FFF => self.ram[(address & 0x1FFF) as usize],

            // YM2612 status.
            // Bit 7 = busy. Stub returns not busy so 68K/Z80 init code can progress.
            0x4000..=0x4003 => 0x00,

            0x8000..=0xFFFF => self.bank_window[(address - 0x8000) as usize],

            _ => 0xFF,
        }
    }

    /// Write to the Z80-visible address space.
    /// Used both by the Z80 CPU and by the 68K through $A00000-$A0FFFF.
    pub fn write_z80_space(&mut self, address: u16, value: u8) {
        match address {
            0x0000..=0x1FFF => self.ram[address as usize] = value,
            0x2000..=0x3FFF => self.ram[(address & 0x1FFF) as usize] = value,

            // YM2612 — latch address or enqueue data write.
            0x4000 => self.ym2612_addr[0] = value,
            0x4001 => self.ym2612_writes.push((0, self.ym2612_addr[0], value)),
            0x4002 => self.ym2612_addr[1] = value,
            0x4003 => self.ym2612_writes.push((1, self.ym2612_addr[1], value)),

            // Bank register: one bit per write.
            0x6000..=0x60FF => self.shift_bank_bit(value),

            // PSG write port.
            0x6100 | 0x7F11 => self.psg_writes.push(value),

            // 68K bank window.
            0x8000..=0xFFFF => {
                self.bank_window[(address - 0x8000) as usize] = value;
            }

            _ => {}
        }
    }
}

impl Default for Z80Bus {
    fn default() -> Self { Z80Bus::new() }
}

impl Machine for Z80Bus {
    fn peek(&mut self, address: u16) -> u8 {
        self.read_z80_space(address)
    }

    fn poke(&mut self, address: u16, value: u8) {
        self.write_z80_space(address, value)
    }

    fn port_in(&mut self, _address: u16) -> u8 { 0xFF }
    fn port_out(&mut self, _address: u16, _value: u8) {}
}

// ── Z80 CPU wrapper ───────────────────────────────────────────────────────────

pub struct Z80 {
    pub cpu: Cpu,
    pub bus: Z80Bus,
    /// Cumulative Z80 cycles executed (for interleave scheduling)
    pub cycles: u64,
}

impl Z80 {
    pub fn new() -> Self {
        Z80 { cpu: Cpu::new(), bus: Z80Bus::new(), cycles: 0 }
    }

    /// Assert the hardware reset line.  The Z80 will restart from address 0x0000.
    pub fn reset(&mut self) {
        self.cpu.signal_reset();
    }

    /// Assert the /INT line (driven by YM2612 timer overflow).
    pub fn interrupt(&mut self) {
        self.cpu.signal_interrupt(true);
    }

    /// Execute one Z80 instruction.  Returns the number of Z80 cycles consumed.
    pub fn step(&mut self) -> u32 {
        if self.cpu.is_halted() {
            return 4; // HALT idles at 4 cycles until an interrupt
        }
        let before = self.cpu.cycle_count();
        self.cpu.execute_instruction(&mut self.bus);
        let elapsed = (self.cpu.cycle_count() - before) as u32;
        self.cycles += elapsed as u64;
        elapsed
    }

    /// Run until at least `target_cycles` Z80 cycles have been consumed.
    pub fn run_cycles(&mut self, target_cycles: u32) {
        let mut remaining = target_cycles;
        while remaining > 0 {
            let c = self.step();
            remaining = remaining.saturating_sub(c);
        }
    }

    pub fn pc(&self) -> u16 { self.cpu.immutable_registers().pc() }
    pub fn is_halted(&self) -> bool { self.cpu.is_halted() }
}

impl Default for Z80 {
    fn default() -> Self { Z80::new() }
}

// ── Top-level APU ─────────────────────────────────────────────────────────────

/// Owns the Z80, PSG, and YM2612.
pub struct Apu {
    pub z80:    Z80,
    pub psg:    Psg,
    pub ym:     Ym2612,
    /// True while the 68K holds the Z80 bus (Z80 paused).
    pub bus_req:  bool,
    /// True while the 68K is holding the Z80 in reset.
    pub in_reset: bool,
}

impl Apu {
    pub fn new() -> Self {
        let mut apu = Apu {
            z80: Z80::new(),
            psg: Psg::new(),
            ym:  Ym2612::new(),
            bus_req: false,
            in_reset: true,
        };
        apu.z80.reset();
        apu
    }

    /// Run the Z80 for approximately `z80_cycles` cycles.
    /// No-ops when bus is requested or CPU is in reset.
    pub fn run(&mut self, z80_cycles: u32) {
        if self.bus_req || self.in_reset { return; }
        self.z80.run_cycles(z80_cycles);
    }

    /// Called by the bus when the 68K writes to 0xA11100 (Z80 BUSREQ).
    /// `request = true` means the 68K wants the bus.
    pub fn set_bus_req(&mut self, request: bool) {
        self.bus_req = request;
    }

    /// Called by the bus when the 68K writes to 0xA11200 (Z80 RESET).
    /// `active = true` means the Z80 is held in reset.
    pub fn set_reset(&mut self, active: bool) {
        if active && !self.in_reset {
            self.z80.reset();
        }
        self.in_reset = active;
    }

    /// Flush accumulated PSG writes from the Z80's write queue into the PSG chip.
    pub fn drain_psg_writes(&mut self) {
        for byte in self.z80.bus.psg_writes.drain(..) {
            self.psg.write(byte);
        }
    }

    /// Flush accumulated YM2612 writes from the Z80's write queue into the chip.
    pub fn drain_ym_writes(&mut self) {
        for (part, addr, data) in self.z80.bus.ym2612_writes.drain(..) {
            self.ym.write(part, addr, data);
        }
    }

    /// Generate one video frame of stereo i16 audio at `sample_rate` Hz.
    ///
    /// Drains both write queues, synthesises PSG (mono → stereo) and YM2612
    /// (stereo), then mixes them into a single interleaved [L, R, …] buffer.
    pub fn generate_audio_frame(&mut self, sample_rate: u32) -> Vec<i16> {
        self.drain_psg_writes();
        self.drain_ym_writes();

        let n = sample_rate as usize / 60; // ≈ 735 @ 44100 Hz

        let psg_mono = self.psg.generate_samples(sample_rate, n);
        let ym_stereo = self.ym.generate_samples(sample_rate, n);

        // Mix PSG (mono, scaled ÷2 for headroom) with YM2612 (stereo).
        (0..n).flat_map(|i| {
            let psg = psg_mono[i] / 2;
            let ym_l = ym_stereo[i * 2];
            let ym_r = ym_stereo[i * 2 + 1];
            let l = (psg as i32 + ym_l as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            let r = (psg as i32 + ym_r as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            [l, r]
        }).collect()
    }
}

impl Default for Apu {
    fn default() -> Self { Apu::new() }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn z80_bus_ram_roundtrip() {
        let mut bus = Z80Bus::new();
        bus.poke(0x0042, 0xAB);
        assert_eq!(bus.peek(0x0042), 0xAB);
    }

    #[test]
    fn z80_bus_ram_mirror() {
        let mut bus = Z80Bus::new();
        bus.poke(0x0100, 0xCD);
        assert_eq!(bus.peek(0x2100), 0xCD, "0x2000+ should mirror Z80 RAM");
    }

    #[test]
    fn z80_bus_bank_register_shift() {
        let mut bus = Z80Bus::new();
        // Shift in the pattern 1_0000_0001 (9 bits, LSB first → bank = 0x080)
        // Writing bit 1 first (LSB of bank address):
        for bit in [1u8, 0, 0, 0, 0, 0, 0, 0, 1] {
            bus.poke(0x6000, bit);
        }
        // After 9 shifts: bank_addr should be 0x101... let me think
        // bank_addr starts at 0, each write shifts right and OR's bit 8 with the new bit
        // Write 1: bank = (0 >> 1) | (1 << 8) = 0x100
        // Write 0: bank = (0x100 >> 1) | (0 << 8) = 0x080
        // Write 0: bank = 0x040
        // Write 0: bank = 0x020
        // Write 0: bank = 0x010
        // Write 0: bank = 0x008
        // Write 0: bank = 0x004
        // Write 0: bank = 0x002
        // Write 1: bank = (0x002 >> 1) | (1 << 8) = 0x101
        assert_eq!(bus.bank_addr, 0x101);
        assert_eq!(bus.bank_start(), 0x101 << 15);
    }

    #[test]
    fn z80_executes_nop() {
        let mut z80 = Z80::new();
        z80.bus.ram[0] = 0x00; // NOP at address 0
        z80.cpu.registers().set_pc(0);
        let cycles = z80.step();
        assert_eq!(z80.pc(), 1, "PC should advance past NOP");
        assert!(cycles > 0, "NOP should consume cycles");
    }

    #[test]
    fn z80_reset_restarts_from_zero() {
        let mut z80 = Z80::new();
        // Run a few NOPs to advance PC
        for _ in 0..4 { z80.bus.ram[z80.pc() as usize] = 0x00; }
        for _ in 0..4 { z80.step(); }
        assert!(z80.pc() > 0);
        z80.reset();
        // After a reset cycle, PC should be back at 0
        z80.bus.ram[0] = 0x00;
        z80.step();
        // PC = 1 after first NOP post-reset
        assert_eq!(z80.pc(), 1);
    }

    #[test]
    fn z80_ym2612_write_queued() {
        let mut bus = Z80Bus::new();
        bus.poke(0x4000, 0x28); // latch address 0x28 for part 0
        bus.poke(0x4001, 0xF0); // write data 0xF0 to part 0 reg 0x28
        assert_eq!(bus.ym2612_writes.len(), 1);
        assert_eq!(bus.ym2612_writes[0], (0, 0x28, 0xF0));
    }

    #[test]
    fn z80_psg_write_queued() {
        let mut bus = Z80Bus::new();
        bus.poke(0x7F11, 0x9F); // PSG volume register write
        assert_eq!(bus.psg_writes, vec![0x9F]);
    }

    #[test]
    fn apu_does_not_run_when_reset() {
        let mut apu = Apu::new();
        apu.z80.bus.ram[0] = 0x00; // NOP
        apu.run(100); // should be a no-op while in_reset=true
        assert_eq!(apu.z80.pc(), 0, "Z80 should not advance while in reset");
    }

    #[test]
    fn apu_runs_after_reset_released() {
        let mut apu = Apu::new();
        apu.z80.bus.ram[0] = 0x00; // NOP
        apu.set_reset(false); // release reset
        apu.run(8);
        assert!(apu.z80.pc() > 0, "Z80 should advance after reset is released");
    }
}
