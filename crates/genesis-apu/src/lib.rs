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

use std::sync::Arc;
use iz80::{Cpu, Machine};
use serde::{Deserialize, Serialize};

/// Z80 clock of an NTSC console (master clock / 15), the default.
const NTSC_Z80_CLOCK: u32 = 3_579_545;

// ── Z80 bus ───────────────────────────────────────────────────────────────────

/// The Z80's view of its address space.
#[derive(Serialize, Deserialize)]
pub struct Z80Bus {
    /// 8 KB of Z80-local RAM (addresses 0x0000–0x1FFF, mirrored to 0x3FFF)
    #[serde(with = "genesis_core::state::bytes")]
    pub ram: Box<[u8; 0x2000]>,

    /// 9-bit bank register: selects a 32 KB window into the 68K address space
    /// at 0x8000–0xFFFF.  Loaded one bit at a time via writes to 0x6000.
    bank_addr: u16,

    /// Cartridge ROM, read through the bank window.
    #[serde(skip)]
    pub cart: Arc<[u8]>,

    /// YM2612 timers; live here so status reads see them cycle by cycle.
    pub timers: ym2612::Timers,

    // ── Audio-chip register state ──────────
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
            cart:           Arc::from([]),
            timers:         ym2612::Timers::default(),
            ym2612_addr:    [0; 2],
            ym2612_writes:  Vec::new(),
            psg_writes:     Vec::new(),
        }
    }

    /// The 68K byte address of the start of the current bank window.
    pub fn bank_start(&self) -> u32 {
        (self.bank_addr as u32) << 15
    }

    fn shift_bank_bit(&mut self, val: u8) {
        self.bank_addr = (self.bank_addr >> 1) | (((val & 1) as u16) << 8);
    }

    /// Read from the Z80-visible address space.
    /// Used both by the Z80 CPU and by the 68K when it accesses $A00000-$A0FFFF.
    pub fn read_z80_space(&mut self, address: u16) -> u8 {
        match address {
            0x0000..=0x1FFF => self.ram[address as usize],
            0x2000..=0x3FFF => self.ram[(address & 0x1FFF) as usize],

            0x4000..=0x4003 => self.timers.status(),

            // Only cartridge ROM is readable; work RAM is not reachable on hardware.
            0x8000..=0xFFFF => {
                let addr = self.bank_start() as usize + (address & 0x7FFF) as usize;
                self.cart.get(addr).copied().unwrap_or(0xFF)
            }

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
            0x4001 => {
                self.timers.write(self.ym2612_addr[0], value);
                self.ym2612_writes.push((0, self.ym2612_addr[0], value));
            }
            0x4002 => self.ym2612_addr[1] = value,
            0x4003 => self.ym2612_writes.push((1, self.ym2612_addr[1], value)),

            // Bank register: one bit per write.
            0x6000..=0x60FF => self.shift_bank_bit(value),

            // PSG write port.
            0x6100 | 0x7F11 => self.psg_writes.push(value),

            // 68K bank window: ROM ignores writes, but the PSG is reachable.
            0x8000..=0xFFFF => {
                let addr = self.bank_start() + (address & 0x7FFF) as u32;
                if addr & 0xFF_FFF9 == 0xC0_0011 { self.psg_writes.push(value); }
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

/// Save-state form of the Z80 core, using iz80's own complete serialization.
mod z80_core {
    use serde::{de::Error, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(cpu: &iz80::Cpu, s: S) -> Result<S::Ok, S::Error> {
        genesis_core::state::bytes::serialize(&cpu.serialize(), s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<iz80::Cpu, D::Error> {
        let data: Vec<u8> = genesis_core::state::bytes::deserialize(d)?;
        let mut cpu = iz80::Cpu::new();
        cpu.deserialize(&data).map_err(D::Error::custom)?;
        Ok(cpu)
    }
}

#[derive(Serialize, Deserialize)]
pub struct Z80 {
    #[serde(with = "z80_core")]
    pub cpu: Cpu,
    pub bus: Z80Bus,
    /// Level of the /INT line (the VDP holds it for one scanline per VBlank).
    pub int_line: bool,
    /// Cumulative Z80 cycles executed (for interleave scheduling)
    pub cycles: u64,
}

impl Z80 {
    pub fn new() -> Self {
        Z80 { cpu: Cpu::new(), bus: Z80Bus::new(), int_line: false, cycles: 0 }
    }

    /// Assert the hardware reset line.  The Z80 will restart from address 0x0000.
    pub fn reset(&mut self) {
        self.cpu.signal_reset();
    }

    /// Execute one Z80 instruction.  Returns the number of Z80 cycles consumed.
    pub fn step(&mut self) -> u32 {
        // iz80 leaves HALT whenever its interrupt input is set, even with
        // interrupts disabled, and panics in modes 0 and 2. Only raise the
        // input when the interrupt can really be taken, in mode 1.
        let (enabled, mode) = self.cpu.immutable_registers().get_interrupt_mode();
        self.cpu.signal_interrupt(self.int_line && enabled && mode == 1);

        if self.cpu.is_halted() {
            return 4; // HALT idles at 4 cycles until an interrupt
        }
        let before = self.cpu.cycle_count();
        self.cpu.execute_instruction(&mut self.bus);
        let elapsed = (self.cpu.cycle_count() - before) as u32;
        self.cycles += elapsed as u64;
        elapsed
    }

    pub fn pc(&self) -> u16 { self.cpu.immutable_registers().pc() }
    pub fn is_halted(&self) -> bool { self.cpu.is_halted() }
}

impl Default for Z80 {
    fn default() -> Self { Z80::new() }
}

// ── Top-level APU ─────────────────────────────────────────────────────────────

/// Owns the Z80, PSG, and YM2612.
#[derive(Serialize, Deserialize)]
pub struct Apu {
    pub z80:    Z80,
    pub psg:    Psg,
    pub ym:     Ym2612,
    /// True while the 68K holds the Z80 bus (Z80 paused).
    pub bus_req:  bool,
    /// True while the 68K is holding the Z80 in reset.
    pub in_reset: bool,
    #[serde(skip)]
    sample_rate: u32,
    /// Z80 clock in Hz; differs between NTSC and PAL consoles.
    z80_clock: u32,
    /// Cycles already run beyond what `run` was asked for.
    overrun: u32,
    /// Progress towards the next output sample, in units of 1/sample_rate cycles.
    sample_clock: u32,
    /// Interleaved stereo output not yet collected by `take_audio`.
    #[serde(skip)]
    audio: Vec<i16>,
}

impl Apu {
    pub fn new() -> Self {
        let mut apu = Apu {
            z80: Z80::new(),
            psg: Psg::new(),
            ym:  Ym2612::new(),
            bus_req: false,
            in_reset: true,
            sample_rate: 44_100,
            z80_clock: NTSC_Z80_CLOCK,
            overrun: 0,
            sample_clock: 0,
            audio: Vec::new(),
        };
        apu.z80.reset();
        apu
    }

    /// Take over what save states leave out from the APU being replaced.
    /// Uncollected output is dropped.
    pub fn keep_host_state(&mut self, old: &mut Apu) {
        self.sample_rate = old.sample_rate;
        self.z80.bus.cart = old.z80.bus.cart.clone();
    }

    /// Set the output sample rate in Hz.
    pub fn set_sample_rate(&mut self, hz: u32) { self.sample_rate = hz; }

    /// Set the Z80 clock in Hz.
    pub fn set_z80_clock(&mut self, hz: u32) { self.z80_clock = hz; }

    /// Drive the Z80 /INT line.
    pub fn set_int(&mut self, active: bool) { self.z80.int_line = active; }

    /// Advance the sound hardware by `z80_cycles`. The timers and sound chips
    /// always run; the Z80 itself is paused by BUSREQ or RESET.
    /// Instruction overshoot is deducted from the next call.
    pub fn run(&mut self, z80_cycles: u32) {
        let mut elapsed = self.overrun;
        while elapsed < z80_cycles {
            let cycles = if self.bus_req || self.in_reset {
                (z80_cycles - elapsed).min(16)
            } else {
                self.z80.step()
            };
            if self.z80.bus.timers.tick(cycles) {
                self.drain_ym_writes(); // in order with what was written before
                self.ym.csm_key_on();
            }
            self.advance_audio(cycles);
            elapsed += cycles;
        }
        self.overrun = elapsed - z80_cycles;
    }

    /// Emit the output samples due after `cycles`, applying register writes at
    /// the sample where they happened (sample playback depends on this).
    fn advance_audio(&mut self, cycles: u32) {
        self.sample_clock += cycles * self.sample_rate;
        while self.sample_clock >= self.z80_clock {
            self.sample_clock -= self.z80_clock;
            self.drain_psg_writes();
            self.drain_ym_writes();
            // The chips assume NTSC clocks. Running them slower is the same as
            // sampling them proportionally faster.
            let rate = self.sample_rate as f64 * NTSC_Z80_CLOCK as f64 / self.z80_clock as f64;
            // PSG is halved for headroom.
            let psg = self.psg.next_sample(rate) / 2;
            let [l, r] = self.ym.next_sample(rate);
            self.audio.push(psg.saturating_add(l));
            self.audio.push(psg.saturating_add(r));
        }
    }

    /// Take the interleaved stereo samples produced since the last call.
    pub fn take_audio(&mut self) -> Vec<i16> { std::mem::take(&mut self.audio) }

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
            // The same line resets the YM2612.
            self.ym = Ym2612::new();
            self.z80.bus.timers = ym2612::Timers::default();
            self.z80.bus.ym2612_writes.clear();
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

    /// APU out of reset, running `code` from address 0.
    fn apu_with_code(code: &[u8]) -> Apu {
        let mut apu = Apu::new();
        apu.z80.bus.ram[..code.len()].copy_from_slice(code);
        apu.set_reset(false);
        apu
    }

    #[test]
    fn vblank_interrupt_reaches_z80_handler() {
        // LD SP,1F00; IM 1; EI; HALT        handler at 0038: LD A,55; LD (1000),A; RET
        let mut apu = apu_with_code(&[0x31, 0x00, 0x1F, 0xED, 0x56, 0xFB, 0x76]);
        apu.z80.bus.ram[0x38..0x3E].copy_from_slice(&[0x3E, 0x55, 0x32, 0x00, 0x10, 0xC9]);
        apu.run(228);
        assert_eq!(apu.z80.bus.ram[0x1000], 0, "still halted");
        apu.set_int(true);
        apu.run(228);
        assert_eq!(apu.z80.bus.ram[0x1000], 0x55);
    }

    #[test]
    fn masked_interrupt_does_not_leave_halt() {
        let mut apu = apu_with_code(&[0xF3, 0x76, 0x3E, 0x55, 0x32, 0x00, 0x10]); // DI; HALT; ...
        apu.set_int(true);
        apu.run(500);
        assert_eq!(apu.z80.bus.ram[0x1000], 0);
    }

    #[test]
    fn bank_switch_takes_effect_immediately() {
        let mut bus = Z80Bus::new();
        let mut rom = vec![0u8; 0x10000];
        rom[0x8005] = 0xAB;
        bus.cart = rom.into();
        for bit in [1u8, 0, 0, 0, 0, 0, 0, 0, 0] { bus.poke(0x6000, bit); }
        assert_eq!(bus.peek(0x8005), 0xAB);
    }

    #[test]
    fn dac_writes_land_on_separate_samples() {
        let mut apu = Apu::new();
        for (reg, val) in [(0x2B, 0x80), (0x2A, 0xFF)] {
            apu.z80.bus.write_z80_space(0x4000, reg);
            apu.z80.bus.write_z80_space(0x4001, val);
        }
        apu.run(200); // two samples
        apu.z80.bus.write_z80_space(0x4001, 0x00);
        apu.run(200);
        let out = apu.take_audio();
        assert!(out[0] > 0);
        assert!(*out.last().unwrap() < 0);
    }

    #[test]
    fn one_second_of_cycles_gives_one_second_of_audio() {
        for clock in [NTSC_Z80_CLOCK, 3_546_895] {
            let mut apu = Apu::new();
            apu.set_sample_rate(48_000);
            apu.set_z80_clock(clock);
            for _ in 0..1000 { apu.run(clock / 1000); }
            let frames = apu.take_audio().len() / 2;
            assert!((47_985..=48_000).contains(&frames), "{frames}");
        }
    }

    #[test]
    fn pal_clock_lowers_pitch() {
        let edges = |clock: u32| {
            let mut apu = Apu::new();
            apu.set_z80_clock(clock);
            for byte in [0x80, 0x04, 0x90] { apu.psg.write(byte); } // period 64, full volume
            for _ in 0..10 { apu.run(clock / 10); }
            let left: Vec<i16> = apu.take_audio().into_iter().step_by(2).collect();
            left.windows(2).filter(|w| w[0] == 0 && w[1] > 0).count() as f64
        };
        let ratio = edges(3_546_895) / edges(NTSC_Z80_CLOCK);
        assert!((ratio - 0.99088).abs() < 0.001, "{ratio}");
    }

    #[test]
    fn csm_mode_repeats_the_note_at_the_rate_of_timer_a() {
        let mut apu = Apu::new();
        apu.set_sample_rate(48_000);
        // Channel 3: about 1 kHz from OP4 only, restarted by timer A every
        // 256 steps, without any write to the key register.
        for (reg, val) in [
            (0xA6, 0x24), (0xA2, 0xD3), (0xB2, 7), (0xB6, 0xC0),
            (0x3E, 1), (0x5E, 31), (0x8E, 0x0F), (0x4E, 0),
            (0x24, 0xC0), (0x25, 0), (0x27, 0x81),
        ] {
            apu.z80.bus.write_z80_space(0x4000, reg);
            apu.z80.bus.write_z80_space(0x4001, val);
        }
        for _ in 0..100 { apu.run(NTSC_Z80_CLOCK / 100); }
        let left: Vec<f64> = apu.take_audio().into_iter().step_by(2).map(f64::from).collect();
        // The sound repeats after 256 steps of 144 68K clocks: 230.7 samples.
        let period = 256.0 * 144.0 * 7.0 / 15.0 / NTSC_Z80_CLOCK as f64 * 48_000.0;
        let start = |n: f64| (n * period) as usize;
        let power = |from: usize| left[from..from + 40].iter().map(|v| v * v).sum::<f64>();
        for n in 1..200 {
            let (loud, quiet) = (power(start(n as f64) + 1), power(start(n as f64 + 0.75)));
            assert!(loud > 1e6 && loud > quiet * 20.0, "note {n}: {loud} then {quiet}");
        }
    }
}
